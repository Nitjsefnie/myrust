// Copyright (c) 2006, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/partition_info.cc, sql/parse_tree_partitions.cc (what it makes of the tree).

//! The partitioning that a statement describes: from its tree to `PartitionInfo`, and the checks that need no table.

use crate::handler::ha_resolve_by_name_raw;
use crate::table::{IdentNameCheck, check_table_name, same_ident};
use errors::*;
use handler::*;
use item::{ItemId, ItemKind, Items, Walk};
use parser::{
    Expr, KeyAlgorithm as TreeKeyAlgorithm, PartValues, PtPartDefinition, PtPartTypeDef, PtPartValueItem, PtPartition,
    PtPartitionOption, SubPartitionBy,
};
use query::{Lex, ParseContext, Resolver};
use session::sql_mode::MODE_NO_DIR_IN_CREATE;
use session::{Reported, Severity, Thd};
use strings::{SqlString, my_charset_utf8mb3_general_ci as system_charset_info};

/// `check_partition_func_processor`: whether a partitioning function may be made of this.
pub fn is_partition_func_allowed(items: &Items, id: ItemId) -> bool {
    const FUNCTIONS: [&str; 27] = [
        "+",
        "-",
        "*",
        "DIV",
        "%",
        "mod",
        "abs",
        "ceiling",
        "floor",
        "uuid_short",
        "to_days",
        "to_seconds",
        "dayofmonth",
        "month",
        "dayofyear",
        "hour",
        "minute",
        "quarter",
        "second",
        "yearweek",
        "year",
        "weekday",
        "dayofweek",
        "unix_timestamp",
        "time_to_sec",
        "from_days",
        "extract",
    ];
    !items.walk(id, Walk::Postfix, &mut |items, id| match &items[id].kind {
        ItemKind::Field(_) | ItemKind::Literal(_) | ItemKind::Null | ItemKind::HexBin(_) => false,
        ItemKind::Func(f) => {
            let name = f.imp.func_name();
            !(FUNCTIONS.contains(&name) || name == "microsecond" || name == "ceil")
        }
        _ => true,
    })
}

fn to_string(name: &[u8]) -> String {
    String::from_utf8_lossy(name).into_owned()
}

fn names(list: &[parser::LexString]) -> Vec<String> {
    list.iter().map(|name| to_string(name)).collect()
}

fn key_algorithm(a: TreeKeyAlgorithm) -> PartKeyAlgorithm {
    match a {
        TreeKeyAlgorithm::None => PartKeyAlgorithm::None,
        TreeKeyAlgorithm::V51 => PartKeyAlgorithm::V51,
        TreeKeyAlgorithm::V55 => PartKeyAlgorithm::V55,
    }
}

/// `add_column_list_value`, `init_col_val`: computes a constant of VALUES. `signed` is set by a number below 0.
fn constant(
    thd: &mut Thd,
    text: &[u8],
    expr: Expr,
    val: &mut PartElemValue,
    signed: &mut bool,
) -> Result<PartColumnListVal, Reported> {
    let (mut items, mut tables) = (Items::default(), item::OpenTables::default());
    let mut lex = Lex {
        text: text.into(),
        ..Lex::default()
    };
    let mut r = Resolver {
        thd,
        items: &mut items,
        tables: &mut tables,
        lex: &mut lex,
    };
    let block = r.new_top_level_query()?;
    let mut id = r.itemize(&mut ParseContext::new(block), expr)?;
    let refused = |thd: &mut Thd| Err(thd.my_error(ER_PARTITION_FUNCTION_IS_NOT_ALLOWED, &[]));
    if !is_partition_func_allowed(r.items, id) {
        return refused(r.thd);
    }
    if r.fix_fields(&mut id).is_err() || !r.items[id].base.const_item() {
        return refused(r.thd);
    }
    let base = &r.items[id].base;
    let (unsigned, result_type) = (base.unsigned_flag, base.result_type());
    let none = PartColumnListVal::default();
    let null = PartColumnListVal {
        null_value: true,
        ..none.clone()
    };
    match result_type {
        ItemResult::Int => {
            let Some(value) = r.eval(|cx| cx.val_int(id))? else {
                return Ok(null);
            };
            val.value = value;
            val.unsigned_flag = unsigned || value >= 0;
            *signed |= !val.unsigned_flag;
            Ok(PartColumnListVal {
                constant: Some(PartConstant::Int(value, unsigned)),
                ..none
            })
        }
        ItemResult::String => {
            let mut out = SqlString::default();
            if r.eval(|cx| cx.val_str(id, &mut out))?.is_none() {
                return Ok(null);
            }
            Ok(PartColumnListVal {
                constant: Some(PartConstant::Str(out.as_bytes().to_vec(), out.charset())),
                ..none
            })
        }
        _ => {
            let is_null = r.eval(|cx| cx.val_int(id))?.is_none();
            Ok(PartColumnListVal {
                constant: Some(PartConstant::Other),
                null_value: is_null,
                ..none
            })
        }
    }
}

fn value_list(
    thd: &mut Thd,
    text: &[u8],
    values: Vec<PtPartValueItem>,
    signed: &mut bool,
) -> Result<PartElemValue, Reported> {
    let mut val = PartElemValue::default();
    for item in values {
        let col_val = match item.expr {
            Some(expr) => constant(thd, text, expr, &mut val, signed)?,
            None => PartColumnListVal {
                max_value: true,
                ..PartColumnListVal::default()
            },
        };
        val.col_vals.push(col_val);
    }
    Ok(val)
}

fn set_options(thd: &mut Thd, element: &mut PartitionElement, options: Vec<PtPartitionOption>) -> Result<(), Reported> {
    for option in options {
        match option {
            PtPartitionOption::Tablespace(name) => element.tablespace_name = Some(to_string(&name)),
            PtPartitionOption::Engine(name) => {
                let name = to_string(&name);
                let Some(hton) = crate::handler::ha_resolve_by_name(thd, &name, false) else {
                    return Err(thd.my_error(ER_UNKNOWN_STORAGE_ENGINE, &[(&name).into()]));
                };
                element.engine = Some(hton.name().into());
            }
            PtPartitionOption::Nodegroup(n) => element.nodegroup_id = Some(n as u16),
            PtPartitionOption::MaxRows(n) => element.part_max_rows = n,
            PtPartitionOption::MinRows(n) => element.part_min_rows = n,
            PtPartitionOption::DataDirectory(path) => element.data_file_name = Some(path.to_vec()),
            PtPartitionOption::IndexDirectory(path) => element.index_file_name = Some(path.to_vec()),
            PtPartitionOption::Comment(text) => element.part_comment = text.to_vec(),
        }
    }
    Ok(())
}

/// What `PT_part_definition` and the like put into `part_info`. Without a type of its own it is for ADD or REORGANIZE PARTITION.
pub fn add_definitions(
    thd: &mut Thd,
    text: &[u8],
    info: &mut PartitionInfo,
    definitions: Vec<PtPartDefinition>,
) -> Result<(), Reported> {
    (info.use_default_partitions, info.use_default_num_partitions) = (false, false);
    info.num_parts = definitions.len() as u32;
    for definition in definitions {
        let mut element = PartitionElement {
            partition_name: to_string(&definition.name),
            ..PartitionElement::default()
        };
        let mut signed = false;
        let mut type_ = PartitionType::None;
        match definition.values {
            PartValues::None => {}
            PartValues::LessThan(list) => {
                type_ = PartitionType::Range;
                let maximum = PtPartValueItem {
                    pos: definition.values_pos,
                    expr: None,
                };
                let values = list.map_or_else(|| vec![maximum], |list| list.values);
                let val = value_list(thd, text, values, &mut signed)?;
                if info.num_columns == 0 {
                    info.num_columns = val.col_vals.len() as u32;
                }
                element.list_val_list.push(val);
            }
            PartValues::InItem { item, .. } => {
                type_ = PartitionType::List;
                if info.num_columns == 0 {
                    info.num_columns = 1;
                }
                for value in item.values {
                    let val = value_list(thd, text, vec![value], &mut signed)?;
                    element.list_val_list.push(val);
                }
            }
            PartValues::InList { list, .. } => {
                type_ = PartitionType::List;
                for tuple in list {
                    let val = value_list(thd, text, tuple.values, &mut signed)?;
                    if info.num_columns == 0 {
                        info.num_columns = val.col_vals.len() as u32;
                    }
                    element.list_val_list.push(val);
                }
            }
        }
        if info.part_type == PartitionType::None {
            info.part_type = type_;
        }
        element.signed_flag = signed;
        set_options(thd, &mut element, definition.opt_part_options)?;
        if let Some(list) = definition.opt_sub_partitions {
            info.use_default_subpartitions = false;
            info.use_default_num_subpartitions = false;
            info.num_subparts = list.len() as u32;
            for sub in list {
                let mut of_sub = PartitionElement {
                    subpartitions: Vec::new(),
                    list_val_list: Vec::new(),
                    partition_name: to_string(&sub.name),
                    has_null_value: false,
                    signed_flag: false,
                    ..element.clone()
                };
                set_options(thd, &mut of_sub, sub.options)?;
                element.subpartitions.push(of_sub);
            }
        }
        info.partitions.push(element);
    }
    Ok(())
}

/// The text of an expression without the space around it.
fn expression_text(text: &[u8], pos: parser::Pos) -> Vec<u8> {
    text[pos.cpp.start as usize..pos.cpp.end as usize].trim_ascii().to_vec()
}

/// The expressions of a partitioning, for who resolves them.
#[derive(Default)]
pub struct PartitionExpressions {
    pub part: Option<Expr>,
    pub subpart: Option<Expr>,
}

/// `PT_partition::contextualize`
pub fn partition_info_of(
    thd: &mut Thd,
    text: &[u8],
    tree: PtPartition,
) -> Result<(PartitionInfo, PartitionExpressions), Reported> {
    let mut info = PartitionInfo::new();
    let mut expressions = PartitionExpressions::default();
    let by_expression = |info: &mut PartitionInfo, pos, type_| {
        info.part_type = type_;
        info.part_func_string = expression_text(text, pos);
        info.num_columns = 1;
    };
    match tree.part_type_def {
        PtPartTypeDef::Key {
            is_linear,
            key_algo,
            opt_columns,
        } => {
            info.part_type = PartitionType::Hash;
            info.list_of_part_fields = true;
            info.linear_hash_ind = is_linear;
            info.key_algorithm = key_algorithm(key_algo);
            info.part_field_list = names(&opt_columns.unwrap_or_default());
        }
        PtPartTypeDef::Hash {
            is_linear,
            expr_pos,
            expr,
        } => {
            by_expression(&mut info, expr_pos, PartitionType::Hash);
            info.linear_hash_ind = is_linear;
            expressions.part = Some(expr);
        }
        PtPartTypeDef::RangeExpr { expr_pos, expr } => {
            by_expression(&mut info, expr_pos, PartitionType::Range);
            expressions.part = Some(expr);
        }
        PtPartTypeDef::ListExpr { expr_pos, expr } => {
            by_expression(&mut info, expr_pos, PartitionType::List);
            expressions.part = Some(expr);
        }
        PtPartTypeDef::RangeColumns { ref columns } | PtPartTypeDef::ListColumns { ref columns } => {
            info.part_type = match tree.part_type_def {
                PtPartTypeDef::RangeColumns { .. } => PartitionType::Range,
                _ => PartitionType::List,
            };
            (info.column_list, info.list_of_part_fields) = (true, true);
            info.part_field_list = names(columns);
            info.num_columns = columns.len() as u32;
        }
    }
    if tree.opt_num_parts != 0 {
        info.num_parts = tree.opt_num_parts as u32;
        info.use_default_num_partitions = false;
    }
    if let Some(sub) = tree.opt_sub_part {
        info.subpart_type = PartitionType::Hash;
        // The server knows one sign for both.
        info.linear_hash_ind |= sub.is_linear;
        match sub.by {
            SubPartitionBy::Hash { hash_pos, hash } => {
                info.subpart_func_string = expression_text(text, hash_pos);
                expressions.subpart = Some(hash);
            }
            SubPartitionBy::Key { key_algo, field_names } => {
                info.key_algorithm = key_algorithm(key_algo);
                info.list_of_subpart_fields = true;
                info.subpart_field_list = names(&field_names);
            }
        }
        if sub.opt_num_subparts != 0 {
            info.num_subparts = sub.opt_num_subparts as u32;
            info.use_default_num_subpartitions = false;
        }
    }
    if let Some(definitions) = tree.part_defs {
        add_definitions(thd, text, &mut info, definitions)?;
    }
    Ok((info, expressions))
}

/// `fix_parser_data`, `fix_partition_values`
pub fn fix_parser_data(thd: &mut Thd, info: &mut PartitionInfo) -> Result<(), Reported> {
    let by_value = matches!(info.part_type, PartitionType::Range | PartitionType::List);
    let by_key = match by_value {
        true => info.is_sub_partitioned() && info.list_of_subpart_fields,
        false => info.part_type == PartitionType::Hash && info.list_of_part_fields,
    };
    if by_key && info.key_algorithm == PartKeyAlgorithm::None {
        info.key_algorithm = PartKeyAlgorithm::V55;
    }
    if !by_value {
        return Ok(());
    }
    let (is_range, count) = (info.part_type == PartitionType::Range, info.partitions.len());
    for i in 0..count {
        let element = &mut info.partitions[i];
        if info.column_list {
            for val in &element.list_val_list {
                if val.col_vals.len() != info.num_columns as usize {
                    return Err(thd.my_error(ER_PARTITION_COLUMN_LIST_ERROR, &[]));
                }
                if is_range && val.col_vals.iter().any(|c| c.null_value) {
                    return Err(thd.my_error(ER_NULL_IN_VALUES_LESS_THAN, &[]));
                }
            }
            continue;
        }
        for val in &mut element.list_val_list {
            let [col_val] = &val.col_vals[..] else {
                return Err(thd.my_error(ER_PARTITION_COLUMN_LIST_ERROR, &[]));
            };
            if col_val.max_value {
                if info.defined_max_value || i + 1 != count {
                    return Err(thd.my_error(ER_PARTITION_MAXVALUE_ERROR, &[]));
                }
                (info.defined_max_value, element.max_value, element.range_value) = (true, true, i64::MAX);
                continue;
            }
            val.null_value = col_val.null_value;
            if val.null_value {
                if element.has_null_value {
                    return Err(thd.my_error(ER_MULTIPLE_DEF_CONST_IN_LIST_PART_ERROR, &[]));
                }
                element.has_null_value = true;
            } else if !matches!(col_val.constant, Some(PartConstant::Int(..))) {
                let args = [(&element.partition_name).into()];
                return Err(thd.my_error(ER_VALUES_IS_NOT_INT_TYPE_ERROR, &args));
            }
            if is_range {
                if element.has_null_value {
                    return Err(thd.my_error(ER_NULL_IN_VALUES_LESS_THAN, &[]));
                }
                element.range_value = val.value;
            }
        }
        element.list_val_list.retain(|val| !val.null_value);
    }
    Ok(())
}

/// `set_up_defaults_for_partitioning`
pub fn set_up_defaults_for_partitioning(
    thd: &mut Thd,
    info: &mut PartitionInfo,
    start_no: u32,
) -> Result<(), Reported> {
    if std::mem::replace(&mut info.default_partitions_setup, true) {
        return Ok(());
    }
    let too_many = |thd: &mut Thd| Err(thd.my_error(ER_TOO_MANY_PARTITIONS_ERROR, &[]));
    if info.use_default_partitions {
        match info.part_type {
            PartitionType::Range => return Err(thd.my_error(ER_PARTITIONS_MUST_BE_DEFINED_ERROR, &["RANGE".into()])),
            PartitionType::List => return Err(thd.my_error(ER_PARTITIONS_MUST_BE_DEFINED_ERROR, &["LIST".into()])),
            _ => {}
        }
        info.num_parts = info.num_parts.max(1);
        if info.num_parts > MAX_PARTITIONS {
            return too_many(thd);
        }
        let element = |i| PartitionElement {
            partition_name: format!("p{}", start_no + i),
            ..PartitionElement::default()
        };
        info.partitions.extend((0..info.num_parts).map(element));
        return Ok(());
    }
    if info.is_sub_partitioned() && info.use_default_subpartitions {
        info.num_subparts = info.num_subparts.max(1);
        if info.num_parts.saturating_mul(info.num_subparts) > MAX_PARTITIONS {
            return too_many(thd);
        }
        for part in &mut info.partitions {
            let of_sub = |j| PartitionElement {
                partition_name: format!("{}sp{j}", part.partition_name),
                list_val_list: Vec::new(),
                range_value: 0,
                has_null_value: false,
                signed_flag: false,
                max_value: false,
                ..part.clone()
            };
            part.subpartitions = (0..info.num_subparts).map(of_sub).collect();
        }
    }
    Ok(())
}

/// `find_duplicate_name`
fn find_duplicate_name(info: &PartitionInfo) -> Option<String> {
    let all = info.partitions.iter();
    let all = all.flat_map(|part| std::iter::once(part).chain(&part.subpartitions));
    let mut names: Vec<&str> = all.map(|p| &p.partition_name[..]).collect();
    let order = |a: &str, b: &str| system_charset_info.strnncoll(a.as_bytes(), b.as_bytes(), false);
    names.sort_by(|a, b| order(a, b).cmp(&0));
    let twice = names.windows(2).find(|pair| order(pair[0], pair[1]) == 0)?;
    Some(twice[1].to_owned())
}

/// `check_partition_info`; `is_create`: the engine need not be the same as before. `change`: partitions are added to a table.
pub fn check_partition_info(
    thd: &mut Thd,
    info: &mut PartitionInfo,
    engine: &str,
    engine_is_set: bool,
) -> Result<(), Reported> {
    if info.is_sub_partitioned() {
        if !matches!(info.part_type, PartitionType::Range | PartitionType::List) {
            return Err(thd.my_error(ER_SUBPARTITION_ERROR, &[]));
        }
    } else if !(info.use_default_subpartitions && info.use_default_num_subpartitions) {
        return Err(thd.my_error(ER_SUBPARTITION_ERROR, &[]));
    }
    set_up_defaults_for_partitioning(thd, info, 0)?;
    let tot_partitions = u64::from(info.num_parts) * u64::from(info.num_subparts.max(1));
    if tot_partitions == 0 {
        return Err(thd.my_error(ER_PARTITION_NOT_DEFINED_ERROR, &["partitions".into()]));
    }
    if tot_partitions > MAX_PARTITIONS.into() {
        return Err(thd.my_error(ER_TOO_MANY_PARTITIONS_ERROR, &[]));
    }
    for (i, name) in info.part_field_list.iter().enumerate() {
        if info.part_field_list[i + 1..]
            .iter()
            .any(|other| same_ident(name, other))
        {
            return Err(thd.my_error(ER_SAME_NAME_PARTITION_FIELD, &[name.into()]));
        }
    }
    if let Some(name) = find_duplicate_name(info) {
        return Err(thd.my_error(ER_SAME_NAME_PARTITION, &[(&name).into()]));
    }
    let no_dir = thd.variables.sql_mode & MODE_NO_DIR_IN_CREATE != 0;
    let (mut named, mut unnamed) = (0, 0);
    for part in &mut info.partitions {
        let inherited = part.engine.clone();
        let is_sub = !part.subpartitions.is_empty();
        let (mut subs_named, mut subs_unnamed) = (0, 0);
        for element in std::iter::once(&mut *part).chain(&mut []) {
            warn_if_dir_in_part_elem(thd, element, no_dir);
        }
        for sub in &mut part.subpartitions {
            warn_if_dir_in_part_elem(thd, sub, no_dir);
            check_name(thd, &sub.partition_name)?;
            if sub.engine.is_none() {
                sub.engine.clone_from(&inherited);
            }
            if sub.engine.is_some() {
                subs_named += 1
            } else {
                subs_unnamed += 1
            }
        }
        if is_sub {
            if !engine_is_set && subs_named != 0 && subs_unnamed != 0 {
                return Err(thd.my_error(ER_MIX_HANDLER_ERROR, &[]));
            }
            if part.engine.is_none() && subs_unnamed == 0 {
                part.engine.clone_from(&part.subpartitions[0].engine);
            }
        } else {
            check_name(thd, &part.partition_name)?;
        }
        if part.engine.is_some() {
            named += 1
        } else {
            unnamed += 1
        }
    }
    if !engine_is_set && named != 0 && unnamed != 0 {
        return Err(thd.my_error(ER_MIX_HANDLER_ERROR, &[]));
    }
    // `check_engine_mix`
    let all = info
        .partitions
        .iter()
        .flat_map(|p| std::iter::once(p).chain(&p.subpartitions));
    let mut engines = all.filter_map(|p| p.engine.as_deref());
    let wanted = match engine_is_set {
        true => engine.to_owned(),
        false => engines.clone().next().unwrap_or(engine).to_owned(),
    };
    if engines.any(|e| !e.eq_ignore_ascii_case(&wanted)) {
        return Err(thd.my_error(ER_MIX_HANDLER_ERROR, &[]));
    }
    if ha_resolve_by_name_raw(&wanted).is_some_and(|hton| hton.flags() & HTON_NO_PARTITION != 0) {
        let _ = thd.my_error(ER_PARTITION_MERGE_ERROR, &[]);
        return Err(thd.my_error(ER_MIX_HANDLER_ERROR, &[]));
    }
    Ok(())
}

fn check_name(thd: &mut Thd, name: &str) -> Result<(), Reported> {
    match check_table_name(name) {
        IdentNameCheck::Ok => Ok(()),
        IdentNameCheck::Wrong => Err(thd.my_error(ER_WRONG_PARTITION_NAME, &[])),
        IdentNameCheck::TooLong => Err(thd.my_error(ER_TOO_LONG_IDENT, &[name.into()])),
    }
}

fn warn_if_dir_in_part_elem(thd: &mut Thd, element: &mut PartitionElement, no_dir: bool) {
    if !no_dir {
        return;
    }
    for (name, option) in [
        (&mut element.data_file_name, "DATA DIRECTORY"),
        (&mut element.index_file_name, "INDEX DIRECTORY"),
    ] {
        if name.take().is_some() {
            thd.push_warning(Severity::Warning, WARN_OPTION_IGNORED, &[option.into()]);
        }
    }
}
