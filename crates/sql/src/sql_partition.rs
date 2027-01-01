// Copyright (c) 2005, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_partition.cc, sql/dd/dd_table.cc (fill_dd_partition_from_create_info), sql/dd_table_share.cc
// (fill_partitioning_from_dd).

//! Partitioned tables of the server: the function on the columns of a table, the text of the partitioning, and its place in the dictionary.

use crate::partition_info::*;
use crate::sp::append_unescaped;
use crate::sql_show::append_identifier;
use crate::table::same_ident;
use crate::value_generator::with_parse_mode;
use dd::{
    EnumDefaultPartitioning as Default_, EnumPartitionType as Type, EnumSubpartitionType as SubType, Partition,
    PartitionValue, Table as DdTable,
};
use errors::*;
use handler::*;
use item::{
    EvalContext, ItemId, ItemKind, Items, NoServices, OpenTables, Printer, QT_NO_DB, QT_NO_TABLE, QT_ORDINARY, TableId,
    Walk,
};
use mysys::my_time::{TIME_NO_ZERO_DATE, TIME_NO_ZERO_IN_DATE, calc_daynr, check_date, non_zero_date};
use parser::{Expr, GrammarSelector, ParserOptions, PartialTree, Statement};
use query::{Lex, ParseContext, Resolver, parse_sql, parser_options};
use session::sql_mode::MODE_NO_DIR_IN_CREATE;
use session::{Reported, Thd};
use std::sync::Arc;
use strings::{CharsetInfo, my_charset_utf8mb3_general_ci as system_charset_info, my_convert};

const TABLE: TableId = TableId(0);
/// `PARTITION_EXPR_CHAR_LEN`
const PARTITION_EXPR_CHAR_LEN: usize = 2048;

/// The partitioning expressions on a table of the same definition, whose record takes each row.
struct Function {
    items: Items,
    tables: OpenTables,
    part_expr: Option<ItemId>,
    subpart_expr: Option<ItemId>,
}

impl Function {
    fn new(share: &Arc<TableShare>) -> Function {
        Function {
            items: Items::default(),
            tables: OpenTables {
                tables: vec![Some(Box::new(Table::new(share.clone())))],
            },
            part_expr: None,
            subpart_expr: None,
        }
    }

    /// `fix_fields_part_func`, up to what the table's kind of partitioning asks.
    fn fix_fields(&mut self, thd: &mut Thd, text: &[u8], expr: Expr, is_create: bool) -> Result<ItemId, Reported> {
        let mut lex = Lex {
            text: text.into(),
            ..Lex::default()
        };
        let mut r = Resolver {
            thd,
            items: &mut self.items,
            tables: &mut self.tables,
            lex: &mut lex,
        };
        let block = r.new_top_level_query()?;
        let mut item = r.itemize(&mut ParseContext::new(block), expr)?;
        if is_create && !is_partition_func_allowed(r.items, item) {
            return Err(r.thd.my_error(ER_PARTITION_FUNCTION_IS_NOT_ALLOWED, &[]));
        }
        let mut names = Vec::new();
        r.items.walk(item, Walk::Prefix, &mut |items, id| {
            if let ItemKind::Field(f) = &items[id].kind {
                names.push((id, String::from_utf8_lossy(&f.ident.field_name).into_owned()));
            }
            false
        });
        for (id, name) in names {
            let fields = &r.tables[TABLE].share.fields;
            let Some(number) = fields.iter().position(|f| same_ident(&f.field_name, &name)) else {
                let args = [(&name).into(), "partition function".into()];
                return Err(r.thd.my_error(ER_BAD_FIELD_ERROR, &args));
            };
            r.items.set_field(id, TABLE, &r.tables[TABLE], number as u16);
        }
        r.fix_fields(&mut item)?;
        if self.columns(item).is_empty() {
            return Err(thd.my_error(ER_WRONG_EXPR_IN_PARTITION_FUNC_ERROR, &[]));
        }
        if self.has_invalid_arguments(item) {
            let error = thd.my_error_or_warning(is_create);
            if is_create {
                return Err(error.expect("it was asked for"));
            }
        }
        Ok(item)
    }

    /// `check_valid_arguments_processor`: a function of a column that it does not fit, whose value would depend on the session.
    fn has_invalid_arguments(&self, item: ItemId) -> bool {
        self.items.walk(item, Walk::Postfix, &mut |items, id| {
            let ItemKind::Func(f) = &items[id].kind else {
                return false;
            };
            let has = |types: &[FieldType]| {
                let of_type = |a: &ItemId| {
                    matches!(items[*a].kind, ItemKind::Field(_)) && types.contains(&items[*a].base.data_type)
                };
                f.args.iter().any(of_type)
            };
            let has_date = || has(&[FieldType::Date, FieldType::Datetime]);
            let has_time = || has(&[FieldType::Time, FieldType::Datetime]);
            match f.imp.func_name() {
                "to_days" | "to_seconds" | "dayofmonth" | "month" | "dayofyear" | "quarter" | "yearweek" | "year"
                | "weekday" | "dayofweek" => !has_date(),
                "hour" | "minute" | "second" | "time_to_sec" | "microsecond" => !has_time(),
                "unix_timestamp" => !has(&[FieldType::Timestamp]),
                "from_days" => has_date() || has_time(),
                "extract" => !(has_date() || has_time()),
                _ => has(&[FieldType::Timestamp]),
            }
        })
    }

    fn columns(&self, item: ItemId) -> Vec<u16> {
        let mut set = Bitmap::new(self.tables[TABLE].share.fields.len() as u32);
        self.items.walk(item, Walk::Postfix, &mut |items, id| {
            if let ItemKind::Field(f) = &items[id].kind {
                set.set(f.field_index.into());
            }
            false
        });
        set.iter().map(|f| f as u16).collect()
    }

    /// `get_monotonicity_info`
    fn monotonicity(&self, item: ItemId) -> Monotonicity {
        let f = match &self.items[item].kind {
            ItemKind::Field(_) => return Monotonicity::StrictIncreasing,
            ItemKind::Func(f) => f,
            _ => return Monotonicity::NonMonotonic,
        };
        let Some(&arg) = f.args.first() else {
            return Monotonicity::NonMonotonic;
        };
        if !matches!(self.items[arg].kind, ItemKind::Field(_)) {
            return Monotonicity::NonMonotonic;
        }
        match (f.imp.func_name(), self.items[arg].base.data_type) {
            ("to_days", FieldType::Date) | ("to_seconds", FieldType::Date | FieldType::Datetime) => {
                Monotonicity::StrictIncreasingNotNull
            }
            ("to_days", FieldType::Datetime) => Monotonicity::IncreasingNotNull,
            ("year", FieldType::Date | FieldType::Datetime) | ("unix_timestamp", FieldType::Timestamp) => {
                Monotonicity::Increasing
            }
            _ => Monotonicity::NonMonotonic,
        }
    }

    fn with_row<T>(&mut self, thd: &mut Thd, row: &Record, f: impl FnOnce(&mut EvalContext) -> T) -> T {
        self.tables[TABLE].record[0].buf.copy_from_slice(&row.buf);
        f(&mut EvalContext {
            thd,
            items: &self.items,
            tables: &mut self.tables,
            services: &NoServices,
        })
    }

    /// `print`, for the dictionary
    fn print(&self, thd: &mut Thd, item: ItemId) -> Result<String, Reported> {
        let text = with_parse_mode(thd, |thd| self.items.to_text(thd, item, QT_NO_DB | QT_NO_TABLE));
        let text = String::from_utf8_lossy(&text).into_owned();
        if text.chars().count() > PARTITION_EXPR_CHAR_LEN {
            return Err(thd.my_error(ER_PART_EXPR_TOO_LONG, &[]));
        }
        Ok(text)
    }
}

trait WrongExpr {
    fn my_error_or_warning(&mut self, is_error: bool) -> Option<Reported>;
}

impl WrongExpr for Thd {
    fn my_error_or_warning(&mut self, is_error: bool) -> Option<Reported> {
        if is_error {
            return Some(self.my_error(ER_WRONG_EXPR_IN_PARTITION_FUNC_ERROR, &[]));
        }
        self.push_warning(session::Severity::Warning, ER_WRONG_EXPR_IN_PARTITION_FUNC_ERROR, &[]);
        None
    }
}

impl PartitionFunction for Function {
    fn val_int(&mut self, thd: &mut Thd, row: &Record, is_subpart: bool) -> Result<Option<i64>, Reported> {
        let item = if is_subpart { self.subpart_expr } else { self.part_expr };
        let item = item.expect("the partitioning has an expression");
        let value = self.with_row(thd, row, |cx| cx.val_int(item))?;
        thd.check_error()?;
        Ok(value)
    }

    fn val_int_endpoint(&mut self, thd: &mut Thd, row: &Record, left: bool, include: &mut bool) -> (i64, bool) {
        let item = self.part_expr.expect("the partitioning has an expression");
        let (name, arg) = match &self.items[item].kind {
            ItemKind::Func(f) => (f.imp.func_name(), f.args[0]),
            _ => ("", item),
        };
        let is_date = self.items[arg].base.data_type == FieldType::Date;
        const NULL: (i64, bool) = (i64::MIN, true);
        if !matches!(name, "to_days" | "to_seconds" | "year") {
            let value = self.with_row(thd, row, |cx| cx.val_int(item));
            return value.ok().flatten().map_or(NULL, |value| (value, false));
        }
        let Ok(Some(t)) = self.with_row(thd, row, |cx| cx.val_datetime(arg, 0)) else {
            return NULL;
        };
        let at_midnight = t.hour == 0 && t.minute == 0 && t.second == 0 && t.second_part == 0;
        if name == "year" {
            if left || t.day != 1 || t.month != 1 || !at_midnight {
                *include = true;
            }
            return (t.year.into(), false);
        }
        let days = calc_daynr(t.year, t.month, t.day);
        let flags = TIME_NO_ZERO_DATE | TIME_NO_ZERO_IN_DATE;
        let is_null = check_date(&t, non_zero_date(&t), flags, &mut 0);
        if name == "to_seconds" {
            let seconds = i64::from(t.hour * 3600 + t.minute * 60 + t.second);
            return (days * 86400 + seconds, is_null);
        }
        let at_day_end = t.hour == 23 && t.minute == 59 && t.second == 59;
        // `col < '2007-09-15 00:00:00'` is the same for the days, and `col < '2007-09-15 12:34:56'` is not.
        if !is_date && (is_null || !(if left { at_day_end } else { at_midnight })) {
            *include = true;
        }
        (days, is_null)
    }
}

/// `handle_list_of_fields`; without any they are those of the primary key.
fn list_of_fields(thd: &mut Thd, share: &TableShare, list: &[String], is_hash: bool) -> Result<Vec<u16>, Reported> {
    let not_found = |thd: &mut Thd| thd.my_error(ER_FIELD_NOT_FOUND_PART_ERROR, &[]);
    let mut fields = Vec::new();
    for name in list {
        let Some(number) = share.fields.iter().position(|f| same_ident(&f.field_name, name)) else {
            return Err(not_found(thd));
        };
        fields.push(number as u16);
    }
    if list.is_empty() && is_hash {
        if share.primary_key >= MAX_KEY {
            return Err(not_found(thd));
        }
        let key = &share.keys[share.primary_key as usize];
        fields.extend(key.user_parts().iter().map(|p| p.field_index));
    }
    Ok(fields)
}

/// `set_up_field_array`: what no column of a partitioning may be.
fn check_fields(thd: &mut Thd, share: &TableShare, fields: &[u16], is_subpart: bool) -> Result<(), Reported> {
    if fields.len() > MAX_REF_PARTS as usize {
        let what = if is_subpart {
            "subpartition function"
        } else {
            "partition function"
        };
        return Err(thd.my_error(ER_TOO_MANY_PARTITION_FUNC_FIELDS_ERROR, &[what.into()]));
    }
    for field in fields.iter().map(|&f| &share.fields[f as usize]) {
        if field.real_type() == FieldType::Vector {
            let args = [(&field.field_name).into()];
            return Err(thd.my_error(ER_FIELD_TYPE_NOT_ALLOWED_AS_PARTITION_FIELD, &args));
        }
        if field.flags & BLOB_FLAG != 0 {
            return Err(thd.my_error(ER_BLOB_FIELD_IN_PART_FUNC_ERROR, &[]));
        }
    }
    Ok(())
}

/// `report_part_expr_error`
fn part_expr_error(thd: &mut Thd, function: &Function, item: ItemId, is_subpart: bool) -> Reported {
    if let ItemKind::Field(f) = &function.items[item].kind {
        let name = String::from_utf8_lossy(&f.ident.field_name).into_owned();
        return thd.my_error(ER_FIELD_TYPE_NOT_ALLOWED_AS_PARTITION_FIELD, &[(&name).into()]);
    }
    let what = if is_subpart { "SUBPARTITION" } else { "PARTITION" };
    thd.my_error(ER_PARTITION_FUNC_NOT_ALLOWED_ERROR, &[what.into()])
}

/// `check_part_field`, `fix_column_value_functions`, `expr_to_string`: the value of a column in VALUES, as the column has it and as text.
fn fix_column_value(
    thd: &mut Thd,
    field: &Field,
    value: &mut PartColumnListVal,
    row: &mut Record,
) -> Result<(), Reported> {
    if value.max_value {
        return Ok(());
    }
    if value.null_value {
        if field.is_nullable() {
            field.set_null(thd, row);
        }
        return Ok(());
    }
    let wrong = |thd: &mut Thd| Err(thd.my_error(ER_WRONG_TYPE_COLUMN_VALUE_ERROR, &[]));
    let is_integer = check_part_field(thd, field)?;
    field.set_notnull(row);
    let conditions = thd.da().conditions.len();
    let (sql_mode, check) = (thd.variables.sql_mode, thd.check_for_truncated_fields);
    thd.variables.sql_mode = 0;
    let (stored, text) = match value.constant.clone() {
        Some(PartConstant::Int(number, unsigned)) if is_integer => {
            thd.check_for_truncated_fields = session::CheckFields::Warn;
            let text = match unsigned {
                true => (number as u64).to_string(),
                false => number.to_string(),
            };
            (field.store_int(thd, row, number, unsigned), text.into_bytes())
        }
        Some(PartConstant::Str(bytes, cs)) if !is_integer => {
            thd.check_for_truncated_fields = session::CheckFields::Warn;
            let text = string_constant(&bytes, cs, field.charset);
            (field.store_str(thd, row, &bytes, cs), text)
        }
        _ => {
            thd.variables.sql_mode = sql_mode;
            return wrong(thd);
        }
    };
    (thd.variables.sql_mode, thd.check_for_truncated_fields) = (sql_mode, check);
    if stored != TypeConversionStatus::Ok || thd.da().conditions.len() != conditions {
        return wrong(thd);
    }
    value.text = String::from_utf8_lossy(&text).into_owned();
    Ok(())
}

/// `convert_charset_partition_constant`, `get_cs_converted_part_value_from_string`: text that utf8 does not have is written by its bytes.
fn string_constant(bytes: &[u8], cs: &'static CharsetInfo, field_cs: &'static CharsetInfo) -> Vec<u8> {
    let is_binary = |cs: &CharsetInfo| cs.number == strings::my_charset_bin.number;
    let mut own = vec![0; bytes.len() * 4 + 4];
    let length = match is_binary(cs) || is_binary(field_cs) {
        true => {
            own[..bytes.len()].copy_from_slice(bytes);
            bytes.len()
        }
        false => my_convert(&mut own, field_cs, bytes, cs).0,
    };
    own.truncate(length);
    let mut utf8 = vec![0; own.len() * 4 + 4];
    let (length, errors) = my_convert(&mut utf8, system_charset_info, &own, field_cs);
    let mut text = Vec::new();
    if errors > 0 || is_binary(field_cs) {
        let hex: String = own.iter().map(|b| format!("{b:02X}")).collect();
        text.extend(format!("_{} 0x{hex}", field_cs.csname).bytes());
    } else {
        append_unescaped(&mut text, &utf8[..length]);
    }
    text
}

/// `check_part_field`: whether values of the column are integers.
fn check_part_field(thd: &mut Thd, field: &Field) -> Result<bool, Reported> {
    use FieldType::*;
    match field.real_type() {
        Tiny | Short | Long | Longlong | Int24 => Ok(true),
        Newdate | Date | Time | Time2 | Datetime | Datetime2 | Varchar | String | VarString => Ok(false),
        TinyBlob | MediumBlob | LongBlob | Blob => Err(thd.my_error(ER_BLOB_FIELD_IN_PART_FUNC_ERROR, &[])),
        _ => {
            let args = [(&field.field_name).into()];
            Err(thd.my_error(ER_FIELD_TYPE_NOT_ALLOWED_AS_PARTITION_FIELD, &args))
        }
    }
}

/// `check_range_constants`, `check_list_constants`
pub fn check_constants(thd: &mut Thd, share: &TableShare, info: &mut PartitionInfo) -> Result<(), Reported> {
    let is_range = info.part_type == PartitionType::Range;
    let not_increasing = |thd: &mut Thd| Err(thd.my_error(ER_RANGE_NOT_INCREASING_ERROR, &[]));
    let twice = |thd: &mut Thd| Err(thd.my_error(ER_MULTIPLE_DEF_CONST_IN_LIST_PART_ERROR, &[]));
    (info.has_null_value, info.has_null_part_id) = (false, 0);
    info.range_int_array.clear();
    info.list_array.clear();
    info.col_array.clear();
    for (i, part) in info.partitions.iter().enumerate() {
        if part.has_null_value {
            if info.has_null_value {
                return twice(thd);
            }
            (info.has_null_value, info.has_null_part_id) = (true, i as u32);
        }
    }
    if info.column_list {
        for (i, part) in info.partitions.iter_mut().enumerate() {
            for val in &mut part.list_val_list {
                let mut row = share.new_record();
                for (col_val, &f) in val.col_vals.iter_mut().zip(&info.part_fields) {
                    fix_column_value(thd, &share.fields[f as usize], col_val, &mut row)?;
                }
                info.col_array.push(ColumnTuple {
                    row,
                    max_value: val.col_vals.iter().map(|v| v.max_value).collect(),
                    null_value: val.col_vals.iter().map(|v| v.null_value).collect(),
                    partition_id: i as u32,
                });
            }
        }
        let sql_mode = thd.variables.sql_mode;
        let mut all = std::mem::take(&mut info.col_array);
        let order = |a: &ColumnTuple, b: &ColumnTuple| info.compare_column_values(share, sql_mode, a, b);
        if !is_range {
            all.sort_by(order);
        }
        let good = all.windows(2).all(|pair| order(&pair[0], &pair[1]).is_lt());
        info.col_array = all;
        return match (good, is_range) {
            (true, _) => Ok(()),
            (false, true) => not_increasing(thd),
            (false, false) => twice(thd),
        };
    }
    let domain = |value: i64| match info.part_expr_unsigned {
        true => value.wrapping_sub(i64::MIN),
        false => value,
    };
    if is_range {
        let last = info.partitions.len() - 1;
        for (i, part) in info.partitions.iter().enumerate() {
            let is_max = i == last && info.defined_max_value;
            let value = if is_max { i64::MAX } else { domain(part.range_value) };
            if info
                .range_int_array
                .last()
                .is_some_and(|&before| before > value || before == value && (value < i64::MAX || !is_max))
            {
                return not_increasing(thd);
            }
            info.range_int_array.push(value);
        }
        return Ok(());
    }
    let mut all = Vec::new();
    for (i, part) in info.partitions.iter().enumerate() {
        all.extend(part.list_val_list.iter().map(|val| (domain(val.value), i as u32)));
    }
    all.sort_unstable();
    if all.windows(2).any(|pair| pair[0].0 == pair[1].0) {
        return twice(thd);
    }
    info.list_array = all;
    Ok(())
}

/// `fix_partition_func`: the partitioning of a table whose columns are known. `text` is where the expressions stand.
fn fix_partition_func(
    thd: &mut Thd,
    share: &Arc<TableShare>,
    info: &mut PartitionInfo,
    text: &[u8],
    expressions: PartitionExpressions,
    is_create: bool,
) -> Result<Function, Reported> {
    let mut function = Function::new(share);
    if info.is_sub_partitioned() {
        if info.linear_hash_ind {
            info.set_linear_hash_mask(info.num_subparts);
        }
        if info.list_of_subpart_fields {
            info.subpart_fields = list_of_fields(thd, share, &info.subpart_field_list, false)?;
            info.subpart_fields.sort_unstable();
        } else {
            let expr = expressions.subpart.expect("it has one");
            let item = function.fix_fields(thd, text, expr, is_create)?;
            function.subpart_expr = Some(item);
            info.subpart_fields = function.columns(item);
            check_fields(thd, share, &info.subpart_fields, true)?;
            if function.items[item].base.result_type() != ItemResult::Int {
                return Err(part_expr_error(thd, &function, item, true));
            }
        }
        check_fields(thd, share, &info.subpart_fields, true)?;
    }
    let is_hash = info.part_type == PartitionType::Hash;
    if is_hash && info.linear_hash_ind {
        info.set_linear_hash_mask(info.num_parts);
    }
    if info.list_of_part_fields {
        info.part_fields = list_of_fields(thd, share, &info.part_field_list, is_hash)?;
        if !info.column_list {
            // `set_up_field_array` takes them in the order of the table.
            info.part_fields.sort_unstable();
        }
        check_fields(thd, share, &info.part_fields, false)?;
    } else {
        let expr = expressions.part.expect("it has one");
        let item = function.fix_fields(thd, text, expr, is_create)?;
        function.part_expr = Some(item);
        let base = &function.items[item].base;
        (info.part_expr_unsigned, info.part_expr_monotonicity) = (base.unsigned_flag, function.monotonicity(item));
        let is_int = base.result_type() == ItemResult::Int;
        // `check_signed_flag`
        if !is_hash && info.part_expr_unsigned && info.partitions.iter().any(|p| p.signed_flag) {
            return Err(thd.my_error(ER_PARTITION_CONST_DOMAIN_ERROR, &[]));
        }
        info.part_fields = function.columns(item);
        check_fields(thd, share, &info.part_fields, false)?;
        if is_hash && !is_int {
            return Err(part_expr_error(thd, &function, item, false));
        }
    }
    if !is_hash {
        check_constants(thd, share, info)?;
        if let Some(item) = function.part_expr
            && function.items[item].base.result_type() != ItemResult::Int
        {
            return Err(part_expr_error(thd, &function, item, false));
        }
    }
    let by_expression = function.part_expr.is_some() && check_part_func_fields(share, &info.part_fields, true);
    let sub_by_expression =
        function.subpart_expr.is_some() && check_part_func_fields(share, &info.subpart_fields, true);
    if by_expression || sub_by_expression {
        return Err(thd.my_error(ER_PARTITION_FUNCTION_IS_NOT_ALLOWED, &[]));
    }
    // create_full_part_field_array, check_primary_key, check_unique_keys
    let mut set = Bitmap::new(share.fields.len() as u32);
    for &field in info.part_fields.iter().chain(&info.subpart_fields) {
        set.set(field.into());
    }
    info.full_part_fields = match info.is_sub_partitioned() {
        true => set.iter().map(|f| f as u16).collect(),
        false => info.part_fields.clone(),
    };
    info.full_part_field_set = set;
    let has_all = |key: &Key, fields: &[u16]| {
        let in_key = |f: &u16| key.user_parts().iter().any(|p| p.field_index == *f);
        !fields.is_empty() && fields.iter().all(in_key)
    };
    for (i, key) in share.keys.iter().enumerate() {
        if key.is_unique() && !has_all(key, &info.full_part_fields) {
            let what = if i as u32 == share.primary_key {
                "PRIMARY KEY"
            } else {
                "UNIQUE INDEX"
            };
            return Err(thd.my_error(ER_UNIQUE_KEY_NEED_ALL_FIELDS_IN_PF, &[what.into()]));
        }
    }
    // set_up_charset_field_preps, check_partition_field_length
    let of_charset = |fields: &[u16]| {
        let is_text = |f: &&u16| field_is_partition_charset(&share.fields[**f as usize]);
        fields.iter().filter(is_text).copied().collect::<Vec<_>>()
    };
    if function.part_expr.is_some() {
        info.charset_fields = of_charset(&info.part_fields);
    }
    if function.subpart_expr.is_some() {
        info.subpart_charset_fields = of_charset(&info.subpart_fields);
    }
    let length = |fields: &[u16]| {
        let of_field = |f: &u16| store_length(&share.fields[*f as usize]);
        fields.iter().map(of_field).sum::<u32>()
    };
    if length(&info.part_fields) > MAX_KEY_LENGTH || length(&info.subpart_fields) > MAX_KEY_LENGTH {
        return Err(thd.my_error(ER_PARTITION_FIELDS_TOO_LONG, &[]));
    }
    // set_up_partition_key_maps
    for (i, key) in share.keys.iter().enumerate() {
        let some = |f: &u16| key.user_parts().iter().any(|p| p.field_index == *f);
        let bit = |on: bool| u64::from(on) << i;
        info.all_fields_in_pf |= bit(has_all(key, &info.full_part_fields));
        info.some_fields_in_pf |= bit(info.full_part_fields.iter().any(some));
        if info.is_sub_partitioned() {
            info.all_fields_in_ppf |= bit(has_all(key, &info.part_fields));
            info.all_fields_in_spf |= bit(has_all(key, &info.subpart_fields));
        }
    }
    Ok(function)
}

/// `get_partition_field_store_length`
pub fn store_length(field: &Field) -> u32 {
    let of_length = if field.real_type() == FieldType::Varchar { 2 } else { 0 };
    field.key_length() + u32::from(field.is_nullable()) + of_length
}

/// The partitioning of a new table: checks it against the table's columns and writes it into the object of the dictionary.
pub fn store_partitioning(
    thd: &mut Thd,
    def: &mut DdTable,
    db: &str,
    hton: &Arc<dyn Handlerton>,
    info: &PartitionInfo,
) -> Result<PartitionInfo, Reported> {
    def.partition_type = Type::None;
    def.partitions.clear();
    let whole = Arc::new(def.clone());
    let how = crate::handler::open_as(db, &def.name, "");
    let share = dd::dd_table_share::open_table_def(thd, &whole, &how, hton.clone())?;
    let share = Arc::new(share);
    let mut info = info.clone();
    // The text of a dictionary is what the function is made of, so that both are the same.
    let text = with_partition_text(thd, &info)?;
    let (_, expressions) = parse_partitioning(thd, &text)?;
    let function = fix_partition_func(thd, &share, &mut info, &text, expressions, true)?;
    fill_dd_partition(thd, def, &info, &function)?;
    Ok(info)
}

/// The expressions alone, in the form that `parse_partitioning` reads.
fn with_partition_text(thd: &mut Thd, info: &PartitionInfo) -> Result<Vec<u8>, Reported> {
    let only_functions = PartitionInfo {
        use_default_partitions: true,
        use_default_num_partitions: true,
        use_default_subpartitions: true,
        use_default_num_subpartitions: true,
        part_type: PartitionType::Hash,
        subpart_type: info.subpart_type,
        column_list: false,
        ..info.clone()
    };
    Ok(generate_partition_syntax(thd, &only_functions, false, None))
}

/// The partitioning of an opened table, from the dictionary (`mysql_unpack_partition`): what its share has, and its function.
fn unpack_partition(thd: &mut Thd, share: &Arc<TableShare>) -> Result<(PartitionInfo, Function), Reported> {
    let def = share.dd_table.as_ref().and_then(|def| def.downcast_ref::<DdTable>());
    let from_dd = partitioning_from_dd(def.expect("the table comes from the dictionary"));
    let text = with_parse_mode(thd, |thd| generate_partition_syntax(thd, &from_dd, true, None));
    let (mut info, expressions) = parse_partitioning(thd, &text)?;
    fix_parser_data(thd, &mut info)?;
    set_up_defaults_for_partitioning(thd, &mut info, 0)?;
    // What the text leaves out.
    for (to, from) in info.partitions.iter_mut().zip(&from_dd.partitions) {
        to.part_comment.clone_from(&from.part_comment);
        for (to, from) in to.subpartitions.iter_mut().zip(&from.subpartitions) {
            to.clone_from(from);
        }
    }
    let function = fix_partition_func(thd, share, &mut info, &text, expressions, false)?;
    Ok((info, function))
}

/// Finds out how a table that is described for the first time is divided.
pub fn set_part_info(thd: &mut Thd, share: TableShare) -> Result<TableShare, Reported> {
    if !share.partitioned {
        return Ok(share);
    }
    let shared = Arc::new(share);
    let (info, function) = unpack_partition(thd, &shared)?;
    drop(function);
    let mut share = Arc::try_unwrap(shared).unwrap_or_else(|shared| TableShare::clone(&shared));
    share.part_info = Some(Arc::new(info));
    Ok(share)
}

/// Gives an opened table what its partitioning is computed with.
pub fn open_partitioning(thd: &mut Thd, table: &mut Table) -> Result<(), Reported> {
    let Some(info) = table.share.part_info.clone() else {
        return Ok(());
    };
    let needs_function = !info.part_func_string.is_empty() || !info.subpart_func_string.is_empty();
    let function: Option<Box<dyn PartitionFunction>> = match needs_function {
        true => Some(Box::new(unpack_partition(thd, &table.share)?.1)),
        false => None,
    };
    table.part_info = Some(Box::new(TablePartitions::new(info, function)));
    Ok(())
}

fn parse_partitioning(thd: &mut Thd, text: &[u8]) -> Result<(PartitionInfo, PartitionExpressions), Reported> {
    // The text is of the server itself, whatever the session's character sets are.
    let utf8 = session::charset::CollationId(strings::my_charset_utf8mb4_0900_ai_ci.number as u16);
    let saved = std::mem::replace(&mut thd.variables.collation_connection, utf8);
    let parsed = with_parse_mode(thd, |thd| {
        let options = ParserOptions {
            selector: GrammarSelector::Partition,
            charset: &parser::client_charset::Utf8mb4,
            ..parser_options(thd)?
        };
        let (parsed, _) = parse_sql(thd, text, &options)?;
        let Statement::Partial(PartialTree::Partition(tree)) = parsed.statement else {
            unreachable!("the selector asks for a partitioning");
        };
        let text = parsed.cpp.text(text).to_vec();
        partition_info_of(thd, &text, *tree)
    });
    thd.variables.collation_connection = saved;
    parsed
}

/// `append_identifier` without `OPTION_QUOTE_SHOW_CREATE`: quotes only where the name needs them.
fn append_name(thd: &Thd, out: &mut Vec<u8>, name: &str) {
    let items = Items::default();
    let mut printer = Printer::new(&items, thd, out, QT_ORDINARY);
    printer.quote_only_if_needed = true;
    printer.identifier(name.as_bytes());
}

fn plain_names_of(field_list: &[String], thd: &Thd) -> String {
    let mut out = Vec::new();
    for (i, name) in field_list.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        append_name(thd, &mut out, name);
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn names_of(field_list: &[String], thd: &Thd) -> String {
    let mut out = Vec::new();
    for (i, name) in field_list.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        append_identifier(thd, &mut out, name.as_bytes());
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn number(value: i64, unsigned: bool) -> String {
    if unsigned {
        (value as u64).to_string()
    } else {
        value.to_string()
    }
}

fn column_text(value: &PartColumnListVal) -> &str {
    match (value.max_value, value.null_value) {
        (true, _) => "MAXVALUE",
        (_, true) => "NULL",
        _ => &value.text,
    }
}

/// `add_partition_values`, without the words before it
fn values_text(info: &PartitionInfo, part: &PartitionElement) -> String {
    let tuple = |val: &PartElemValue| {
        let values: Vec<_> = val.col_vals.iter().map(column_text).collect();
        let values = values.join(",");
        let in_parentheses = info.part_type == PartitionType::List && info.part_field_list.len() > 1;
        if in_parentheses { format!("({values})") } else { values }
    };
    if info.part_type == PartitionType::Range {
        return match () {
            () if info.column_list => part.list_val_list.first().map(tuple).unwrap_or_default(),
            () if part.max_value => "MAXVALUE".into(),
            () => number(part.range_value, !part.signed_flag),
        };
    }
    let null = part.has_null_value.then(|| "NULL".to_owned());
    let values = part.list_val_list.iter().map(|val| match info.column_list {
        true => tuple(val),
        false => number(val.value, val.unsigned_flag),
    });
    null.into_iter().chain(values).collect::<Vec<_>>().join(",")
}

/// `add_partition_options`
fn partition_options(thd: &Thd, out: &mut Vec<u8>, part: &PartitionElement) {
    out.push(b' ');
    if let Some(name) = &part.tablespace_name {
        out.extend(b"TABLESPACE = ");
        append_identifier(thd, out, name.as_bytes());
        out.push(b' ');
    }
    let numbers = [
        ("NODEGROUP", part.nodegroup_id.map_or(0, u64::from)),
        ("MAX_ROWS", part.part_max_rows),
        ("MIN_ROWS", part.part_min_rows),
    ];
    for (name, n) in numbers.into_iter().filter(|n| n.1 != 0) {
        out.extend(format!("{name} = {n} ").bytes());
    }
    let mut text = |name: &str, value: &[u8]| {
        out.extend(format!("{name} = ").bytes());
        append_unescaped(out, value);
        out.push(b' ');
    };
    if thd.variables.sql_mode & MODE_NO_DIR_IN_CREATE == 0 {
        for (name, path) in [
            ("DATA DIRECTORY", &part.data_file_name),
            ("INDEX DIRECTORY", &part.index_file_name),
        ] {
            if let Some(path) = path {
                text(name, path);
            }
        }
    }
    if !part.part_comment.is_empty() {
        text("COMMENT", &part.part_comment);
    }
    out.extend(format!("ENGINE = {}", part.engine.as_deref().unwrap_or("InnoDB")).bytes());
}

/// `add_key_with_algorithm`
fn key_with_algorithm(out: &mut Vec<u8>, info: &PartitionInfo, comment_start: Option<&str>) {
    out.extend(b"KEY ");
    let old = info.key_algorithm == PartKeyAlgorithm::V51;
    if !old && (comment_start.is_some() || info.key_algorithm == PartKeyAlgorithm::None) {
        return;
    }
    if comment_start.is_some() {
        out.extend(b"*/ ");
    }
    out.extend(format!("/*!50611 ALGORITHM = {} */ ", if old { 1 } else { 2 }).bytes());
    if let Some(start) = comment_start {
        out.extend(format!("{} ", start.trim_start_matches('\n')).bytes());
    }
}

/// `generate_partition_syntax`
pub fn generate_partition_syntax(
    thd: &Thd,
    info: &PartitionInfo,
    show_partition_options: bool,
    comment_start: Option<&str>,
) -> Vec<u8> {
    let mut out = b" PARTITION BY ".to_vec();
    let by = |out: &mut Vec<u8>, of_fields: bool, fields: &[String], func: &[u8], is_subpart: bool| {
        match info.part_type {
            PartitionType::Range if !is_subpart => out.extend(b"RANGE "),
            PartitionType::List if !is_subpart => out.extend(b"LIST "),
            _ => {
                if info.linear_hash_ind {
                    out.extend(b"LINEAR ");
                }
                if of_fields {
                    key_with_algorithm(out, info, comment_start);
                    out.extend(format!("({})", plain_names_of(fields, thd)).bytes());
                } else {
                    out.extend(b"HASH ");
                }
            }
        }
        if !func.is_empty() {
            out.push(b'(');
            out.extend(func);
            out.push(b')');
        } else if info.column_list && !is_subpart {
            out.extend(format!(" COLUMNS({})", plain_names_of(fields, thd)).bytes());
        }
    };
    by(
        &mut out,
        info.list_of_part_fields,
        &info.part_field_list,
        &info.part_func_string,
        false,
    );
    if !info.use_default_num_partitions && info.use_default_partitions {
        out.extend(format!("\nPARTITIONS {}", info.num_parts).bytes());
    }
    if info.is_sub_partitioned() {
        out.extend(b"\nSUBPARTITION BY ");
        by(
            &mut out,
            info.list_of_subpart_fields,
            &info.subpart_field_list,
            &info.subpart_func_string,
            true,
        );
        if !info.use_default_num_subpartitions && info.use_default_subpartitions {
            out.extend(format!("\nSUBPARTITIONS {}", info.num_subparts).bytes());
        }
    }
    if info.use_default_partitions {
        return out;
    }
    out.extend(b"\n(");
    let is_gone = |p: &&PartitionElement| {
        !matches!(
            p.part_state,
            PartitionState::ToBeDropped | PartitionState::ReorgedDropped
        )
    };
    for (i, part) in info.partitions.iter().filter(is_gone).enumerate() {
        out.extend(if i > 0 { &b",\n PARTITION "[..] } else { b"PARTITION " });
        append_name(thd, &mut out, &part.partition_name);
        match info.part_type {
            PartitionType::Range if part.max_value && !info.column_list => out.extend(b" VALUES LESS THAN MAXVALUE"),
            PartitionType::Range => {
                out.extend(format!(" VALUES LESS THAN ({})", values_text(info, part)).bytes());
            }
            PartitionType::List => out.extend(format!(" VALUES IN ({})", values_text(info, part)).bytes()),
            _ => {}
        }
        if !info.is_sub_partitioned() || info.use_default_subpartitions {
            if show_partition_options {
                partition_options(thd, &mut out, part);
            }
            continue;
        }
        out.extend(b"\n (");
        for (j, sub) in part.subpartitions.iter().enumerate() {
            out.extend(if j > 0 {
                &b",\n  SUBPARTITION "[..]
            } else {
                b"SUBPARTITION "
            });
            append_name(thd, &mut out, &sub.partition_name);
            if show_partition_options {
                partition_options(thd, &mut out, sub);
            }
        }
        out.push(b')');
    }
    out.push(b')');
    out
}

/// What SHOW CREATE TABLE says behind the table's options.
pub fn show_partitioning(thd: &Thd, info: &PartitionInfo) -> Vec<u8> {
    // `set_show_version_string`, `intro_version`: TO_SECONDS came with 5.5.
    let uses_to_seconds = [&info.part_func_string, &info.subpart_func_string]
        .iter()
        .any(|text| text.to_ascii_lowercase().windows(11).any(|w| w == b"to_seconds("));
    let start = if info.column_list || uses_to_seconds {
        "\n/*!50500"
    } else {
        "\n/*!50100"
    };
    let mut out = start.as_bytes().to_vec();
    out.extend(generate_partition_syntax(thd, info, true, Some(start)));
    out.extend(b" */");
    out
}

/// `fill_dd_partition_from_create_info`
fn fill_dd_partition(
    thd: &mut Thd,
    def: &mut DdTable,
    info: &PartitionInfo,
    function: &Function,
) -> Result<(), Reported> {
    let is_old = info.key_algorithm == PartKeyAlgorithm::V51;
    def.partition_type = match (info.part_type, info.column_list, info.list_of_part_fields) {
        (PartitionType::Range, true, _) => Type::RangeColumns,
        (PartitionType::Range, false, _) => Type::Range,
        (PartitionType::List, true, _) => Type::ListColumns,
        (PartitionType::List, false, _) => Type::List,
        (_, _, true) => match (info.linear_hash_ind, is_old) {
            (true, true) => Type::LinearKey51,
            (true, false) => Type::LinearKey55,
            (false, true) => Type::Key51,
            (false, false) => Type::Key55,
        },
        (_, _, false) if info.linear_hash_ind => Type::LinearHash,
        _ => Type::Hash,
    };
    let default = |all: bool, count: bool| match (all, count) {
        (true, true) => Default_::Yes,
        (true, false) => Default_::Number,
        (false, _) => Default_::No,
    };
    // `get_field_list_str`
    let separated = |list: &[String]| {
        let escaped = |name: &String| name.replace('\\', "\\\\").replace(';', "\\;");
        list.iter().map(escaped).collect::<Vec<_>>().join(";")
    };
    match function.part_expr {
        Some(item) => {
            def.partition_expression = function.print(thd, item)?;
            def.partition_expression_utf8.clone_from(&def.partition_expression);
        }
        None => {
            def.partition_expression = separated(&info.part_field_list);
            def.partition_expression_utf8 = names_of(&info.part_field_list, thd);
        }
    }
    def.default_partitioning = default(info.use_default_partitions, info.use_default_num_partitions);
    def.subpartition_type = SubType::None;
    def.default_subpartitioning = Default_::None;
    def.subpartition_expression.clear();
    def.subpartition_expression_utf8.clear();
    if info.is_sub_partitioned() {
        def.subpartition_type = match (info.list_of_subpart_fields, info.linear_hash_ind, is_old) {
            (true, true, true) => SubType::LinearKey51,
            (true, true, false) => SubType::LinearKey55,
            (true, false, true) => SubType::Key51,
            (true, false, false) => SubType::Key55,
            (false, true, _) => SubType::LinearHash,
            (false, false, _) => SubType::Hash,
        };
        match function.subpart_expr {
            Some(item) => {
                def.subpartition_expression = function.print(thd, item)?;
                def.subpartition_expression_utf8
                    .clone_from(&def.subpartition_expression);
            }
            None => {
                def.subpartition_expression = separated(&info.subpart_field_list);
                def.subpartition_expression_utf8 = names_of(&info.subpart_field_list, thd);
            }
        }
        def.default_subpartitioning = default(info.use_default_subpartitions, info.use_default_num_subpartitions);
    }
    let mut number = 0;
    for part in &info.partitions {
        if matches!(
            part.part_state,
            PartitionState::ToBeDropped | PartitionState::ReorgedDropped
        ) {
            continue;
        }
        let mut object = dd_partition(part, &def.engine, number);
        number += 1;
        fill_values(info, part, &mut object);
        for (j, sub) in part.subpartitions.iter().enumerate() {
            object.subpartitions.push(dd_partition(sub, &def.engine, j as u32));
        }
        def.partitions.push(object);
    }
    Ok(())
}

fn dd_partition(part: &PartitionElement, engine: &str, number: u32) -> Partition {
    let mut object = Partition {
        name: part.partition_name.clone(),
        number,
        engine: engine.into(),
        comment: String::from_utf8_lossy(&part.part_comment).into_owned(),
        ..Partition::default()
    };
    let options = &mut object.options;
    if part.part_max_rows != 0 {
        options.set("max_rows", part.part_max_rows);
    }
    if part.part_min_rows != 0 {
        options.set("min_rows", part.part_min_rows);
    }
    for (name, path) in [
        ("data_file_name", &part.data_file_name),
        ("index_file_name", &part.index_file_name),
    ] {
        if let Some(path) = path {
            options.set(name, String::from_utf8_lossy(path));
        }
    }
    if let Some(n) = part.nodegroup_id {
        options.set("nodegroup_id", n);
    }
    // `fill_dd_tablespace_id_or_name`: InnoDB has no partition in a tablespace that the dictionary knows.
    if let Some(name) = part.tablespace_name.as_deref().filter(|n| !n.is_empty()) {
        options.set("tablespace", name);
        options.set_bool("explicit_tablespace", true);
    }
    options.set("secondary_load", 0);
    object
}

fn fill_values(info: &PartitionInfo, part: &PartitionElement, object: &mut Partition) {
    let mut add = |list_num, column_num, max_value, null_value, text: &str| {
        object.values.push(PartitionValue {
            max_value,
            null_value,
            list_num,
            column_num,
            value_utf8: text.into(),
        });
    };
    if info.column_list {
        for (i, val) in part.list_val_list.iter().enumerate() {
            for (j, col) in val.col_vals.iter().enumerate() {
                let text = if col.max_value || col.null_value { "" } else { &col.text };
                add(i as u32, j as u32, col.max_value, col.null_value, text);
            }
        }
    } else if info.part_type == PartitionType::Range {
        let text = number(part.range_value, !part.signed_flag);
        add(0, 0, part.max_value, false, if part.max_value { "" } else { &text });
    } else if info.part_type == PartitionType::List {
        let first = u32::from(part.has_null_value);
        if part.has_null_value {
            add(0, 0, false, true, "");
        }
        for (i, val) in part.list_val_list.iter().enumerate() {
            add(first + i as u32, 0, false, false, &number(val.value, val.unsigned_flag));
        }
    }
    object.description_utf8 = values_text(info, part);
}

/// `fill_partitioning_from_dd`
pub fn partitioning_from_dd(def: &DdTable) -> PartitionInfo {
    let mut info = PartitionInfo::new();
    (info.part_type, info.column_list) = match def.partition_type {
        Type::Range => (PartitionType::Range, false),
        Type::RangeColumns => (PartitionType::Range, true),
        Type::List => (PartitionType::List, false),
        Type::ListColumns => (PartitionType::List, true),
        Type::None => (PartitionType::None, false),
        _ => (PartitionType::Hash, false),
    };
    let by_key = matches!(
        def.partition_type,
        Type::Key51 | Type::Key55 | Type::LinearKey51 | Type::LinearKey55 | Type::Auto | Type::AutoLinear
    );
    info.list_of_part_fields = info.column_list || by_key;
    let sub = def.subpartition_type;
    info.list_of_subpart_fields = matches!(
        sub,
        SubType::Key51 | SubType::Key55 | SubType::LinearKey51 | SubType::LinearKey55
    );
    info.linear_hash_ind = matches!(
        def.partition_type,
        Type::LinearHash | Type::LinearKey51 | Type::LinearKey55 | Type::AutoLinear
    ) || matches!(sub, SubType::LinearHash | SubType::LinearKey51 | SubType::LinearKey55);
    if sub != SubType::None {
        info.subpart_type = PartitionType::Hash;
    }
    let is_old = matches!(def.partition_type, Type::Key51 | Type::LinearKey51)
        || matches!(sub, SubType::Key51 | SubType::LinearKey51);
    info.key_algorithm = match () {
        () if is_old => PartKeyAlgorithm::V51,
        () if by_key || info.list_of_subpart_fields => PartKeyAlgorithm::V55,
        () => PartKeyAlgorithm::None,
    };
    let fill = |of_fields: bool, text: &str| match of_fields {
        true => (field_list(text), Vec::new()),
        false => (Vec::new(), text.as_bytes().to_vec()),
    };
    (info.part_field_list, info.part_func_string) = fill(info.list_of_part_fields, &def.partition_expression);
    (info.subpart_field_list, info.subpart_func_string) =
        fill(info.list_of_subpart_fields, &def.subpartition_expression);
    let defaults = |d: Default_| (d != Default_::No, d != Default_::No && d != Default_::Number);
    (info.use_default_partitions, info.use_default_num_partitions) = defaults(def.default_partitioning);
    (info.use_default_subpartitions, info.use_default_num_subpartitions) = defaults(def.default_subpartitioning);
    for part in &def.partitions {
        let mut element = element_from_dd(part);
        for value in &part.values {
            match (info.part_type, info.column_list) {
                (PartitionType::Range, false) if value.max_value => element.max_value = true,
                (PartitionType::Range, false) => {
                    (element.range_value, element.signed_flag) = signed_number(&value.value_utf8);
                }
                (_, false) if value.null_value || value.value_utf8.is_empty() => element.has_null_value = true,
                (_, false) => {
                    let (number, signed) = signed_number(&value.value_utf8);
                    element.signed_flag |= signed;
                    element.list_val_list.push(PartElemValue {
                        value: number,
                        unsigned_flag: !signed,
                        ..PartElemValue::default()
                    });
                }
                (_, true) => {
                    let list = &mut element.list_val_list;
                    if list.len() <= value.list_num as usize {
                        list.resize(value.list_num as usize + 1, PartElemValue::default());
                    }
                    list[value.list_num as usize].col_vals.push(PartColumnListVal {
                        max_value: value.max_value,
                        null_value: value.null_value,
                        constant: None,
                        text: value.value_utf8.clone(),
                    });
                }
            }
        }
        element.subpartitions = part.subpartitions.iter().map(element_from_dd).collect();
        info.partitions.push(element);
    }
    info.num_parts = info.partitions.len() as u32;
    info.num_subparts = info.partitions.first().map_or(0, |p| p.subpartitions.len() as u32);
    info.num_columns = if info.column_list {
        info.part_field_list.len() as u32
    } else {
        1
    };
    info
}

fn signed_number(text: &str) -> (i64, bool) {
    match text.starts_with('-') {
        true => (text.parse().unwrap_or(0), true),
        false => (text.parse::<u64>().unwrap_or(0) as i64, false),
    }
}

/// `set_field_list`, `eat_str`
fn field_list(text: &str) -> Vec<String> {
    let mut list = Vec::new();
    let mut name = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => name.extend(chars.next()),
            ';' => list.push(std::mem::take(&mut name)),
            c => name.push(c),
        }
    }
    if !name.is_empty() {
        list.push(name);
    }
    list
}

fn element_from_dd(part: &Partition) -> PartitionElement {
    let path = |name: &str| part.options.get_str(name).map(|path| path.as_bytes().to_vec());
    PartitionElement {
        partition_name: part.name.clone(),
        part_comment: part.comment.clone().into_bytes(),
        part_max_rows: part.options.get("max_rows").unwrap_or(0),
        part_min_rows: part.options.get("min_rows").unwrap_or(0),
        data_file_name: path("data_file_name"),
        index_file_name: path("index_file_name"),
        nodegroup_id: part.options.get("nodegroup_id"),
        tablespace_name: part.options.get_str("tablespace").map(str::to_owned),
        engine: Some(part.engine.clone()),
        ..PartitionElement::default()
    }
}
