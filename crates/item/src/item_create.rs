// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item_create.cc.

//! The functions that are called by name. A function that has syntax of its own is made by the resolver from its parse tree node.

use crate::item_cmpfunc::*;
use crate::item_func::*;
use crate::item_func_var::*;
use crate::item_gtid_func::*;
use crate::item_inetfunc::*;
use crate::item_json_func::*;
use crate::item_pfs_func::*;
use crate::item_regexp_func::*;
use crate::item_strfunc::*;
use crate::item_timefunc::*;
use crate::item_vectorfunc::*;
use crate::item_xmlfunc::ItemXmlStrFunc;
use crate::*;
use handler::FieldType;
use mysys::my_time::{MysqlTimeStatus, TimestampType};
use session::sql_time::*;
use session::{Reported, Thd};

/// How many arguments a function takes beside its least and greatest number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Args {
    Any,
    Odd,
    Even,
    /// Any, but only a view of the server itself may call it (`SQL_FN_INTERNAL`).
    Internal,
}

/// `MAX_ARGLIST_SIZE`
const MANY: usize = u32::MAX as usize;

/// One line of `func_array`: how many arguments it takes, and how it is made. `None`: it is not ported yet.
pub struct Builder {
    pub name: &'static str,
    pub min_args: usize,
    pub max_args: usize,
    pub args: Args,
    pub make: Option<fn() -> Box<dyn FuncImpl>>,
}

const fn line(
    name: &'static str,
    min_args: usize,
    max_args: usize,
    args: Args,
    make: Option<fn() -> Box<dyn FuncImpl>>,
) -> Builder {
    Builder {
        name,
        min_args,
        max_args,
        args,
        make,
    }
}

/// Sorted by name; names in lower case.
#[rustfmt::skip]
static FUNC_ARRAY: &[Builder] = &[
    line("abs", 1, 1, Args::Any, Some(|| Box::new(ItemFuncAbs))),
    line("acos", 1, 1, Args::Any, Some(|| Box::new(ItemFuncAcos))),
    line("addtime", 2, 2, Args::Any, Some(|| Box::new(ItemFuncAddTime { datetime: false, subtract: false }))),
    line("aes_decrypt", 2, 6, Args::Any, Some(|| Box::new(ItemFuncAes { encrypts: false }))),
    line("aes_encrypt", 2, 6, Args::Any, Some(|| Box::new(ItemFuncAes { encrypts: true }))),
    line("any_value", 1, 1, Args::Any, Some(|| Box::new(ItemFuncCoalesce("any_value")))),
    line("asin", 1, 1, Args::Any, Some(|| Box::new(ItemFuncAsin))),
    line("atan", 1, 2, Args::Any, Some(|| Box::new(ItemFuncAtan))),
    line("atan2", 1, 2, Args::Any, Some(|| Box::new(ItemFuncAtan))),
    line("benchmark", 2, 2, Args::Any, Some(|| Box::new(ItemFuncBenchmark))),
    line("bin", 1, 1, Args::Any, Some(|| Box::new(ItemFuncConv))),
    line("bin_to_uuid", 1, 2, Args::Any, Some(|| Box::new(ItemFuncBinToUuid))),
    line("bit_count", 1, 1, Args::Any, Some(|| Box::new(ItemFuncBitCount))),
    line("bit_length", 1, 1, Args::Any, Some(|| Box::new(ItemFuncBitLength))),
    line("can_access_column", 3, 3, Args::Internal, None),
    line("can_access_database", 1, 1, Args::Internal, None),
    line("can_access_event", 1, 1, Args::Internal, None),
    line("can_access_resource_group", 1, 1, Args::Internal, None),
    line("can_access_routine", 5, 5, Args::Internal, None),
    line("can_access_table", 2, 2, Args::Internal, None),
    line("can_access_trigger", 2, 2, Args::Internal, None),
    line("can_access_user", 2, 2, Args::Internal, None),
    line("can_access_view", 4, 4, Args::Internal, None),
    line("ceil", 1, 1, Args::Any, Some(|| Box::new(ItemFuncIntVal::ceiling()))),
    line("ceiling", 1, 1, Args::Any, Some(|| Box::new(ItemFuncIntVal::ceiling()))),
    line("char_length", 1, 1, Args::Any, Some(|| Box::new(ItemFuncCharLength))),
    line("character_length", 1, 1, Args::Any, Some(|| Box::new(ItemFuncCharLength))),
    line("coercibility", 1, 1, Args::Any, Some(|| Box::new(ItemFuncCoercibility))),
    line("compress", 1, 1, Args::Any, Some(|| Box::new(ItemFuncCompress))),
    line("concat", 1, MANY, Args::Any, Some(|| Box::new(ItemFuncConcat))),
    line("concat_ws", 2, MANY, Args::Any, Some(|| Box::new(ItemFuncConcatWs))),
    line("connection_id", 0, 0, Args::Any, Some(|| Box::new(ItemFuncConnectionId))),
    line("conv", 3, 3, Args::Any, Some(|| Box::new(ItemFuncConv))),
    line("convert_cpu_id_mask", 1, 1, Args::Internal, None),
    line("convert_interval_to_user_interval", 2, 2, Args::Internal, None),
    line("convert_tz", 3, 3, Args::Any, Some(|| Box::<ItemFuncConvertTz>::default())),
    line("cos", 1, 1, Args::Any, Some(|| Box::new(ItemFuncCos))),
    line("cot", 1, 1, Args::Any, Some(|| Box::new(ItemFuncCot))),
    line("crc32", 1, 1, Args::Any, Some(|| Box::new(ItemFuncCrc32))),
    line("current_role", 0, 0, Args::Any, Some(|| Box::new(ItemFuncCurrentRole))),
    line("current_role_in", 1, 1, Args::Any, None),
    line("current_user_in", 1, 1, Args::Any, None),
    line("date_format", 2, 2, Args::Any, Some(|| Box::new(ItemFuncDateFormat { is_time_format: false }))),
    line("datediff", 2, 2, Args::Any, None),
    line("dayname", 1, 1, Args::Any, Some(|| Box::new(ItemFuncName::new(true)))),
    line("dayofmonth", 1, 1, Args::Any, Some(|| Box::new(ItemFuncDayofmonth))),
    line("dayofweek", 1, 1, Args::Any, Some(|| Box::new(ItemFuncWeekday { odbc_type: true }))),
    line("dayofyear", 1, 1, Args::Any, Some(|| Box::new(ItemFuncDayofyear))),
    line("degrees", 1, 1, Args::Any, Some(|| Box::new(ItemFuncUnits::degrees()))),
    line("elt", 2, MANY, Args::Any, Some(|| Box::new(ItemFuncElt))),
    line("etag", 1, MANY, Args::Any, Some(|| Box::new(ItemFuncEtag))),
    line("exp", 1, 1, Args::Any, Some(|| Box::new(ItemFuncExp))),
    line("export_set", 3, 5, Args::Any, Some(|| Box::new(ItemFuncExportSet))),
    line("extractvalue", 2, 2, Args::Any, Some(|| Box::new(ItemXmlStrFunc::new(false)))),
    line("field", 2, MANY, Args::Any, Some(|| Box::<ItemFuncField>::default())),
    line("find_in_set", 2, 2, Args::Any, Some(|| Box::<ItemFuncFindInSet>::default())),
    line("floor", 1, 1, Args::Any, Some(|| Box::new(ItemFuncIntVal::floor()))),
    line("format_bytes", 1, 1, Args::Any, Some(|| Box::new(ItemFuncPfsFormat { is_time: false }))),
    line("format_pico_time", 1, 1, Args::Any, Some(|| Box::new(ItemFuncPfsFormat { is_time: true }))),
    line("found_rows", 0, 0, Args::Any, Some(|| Box::new(ItemFuncFoundRows))),
    line("from_base64", 1, 1, Args::Any, Some(|| Box::new(ItemFuncFromBase64))),
    line("from_days", 1, 1, Args::Any, Some(|| Box::new(ItemFuncFromDays))),
    line("from_unixtime", 1, 2, Args::Any, Some(|| Box::new(ItemFuncFromUnixtime))),
    line("from_vector", 1, 1, Args::Any, Some(|| Box::new(ItemFuncFromVector))),
    line("get_dd_column_privileges", 3, 3, Args::Internal, None),
    line("get_dd_create_options", 3, 3, Args::Internal, None),
    line("get_dd_index_private_data", 2, 2, Args::Internal, None),
    line("get_dd_index_sub_part_length", 5, 5, Args::Internal, None),
    line("get_dd_property_key_value", 2, 2, Args::Internal, None),
    line("get_dd_schema_options", 1, 1, Args::Internal, None),
    line("get_dd_tablespace_private_data", 2, 2, Args::Internal, None),
    line("get_jdv_property_key_value", 4, 4, Args::Internal, None),
    line("get_lock", 2, 2, Args::Any, Some(|| Box::new(ItemFuncUserLock("get_lock")))),
    line("greatest", 2, MANY, Args::Any, Some(|| Box::new(ItemFuncMinMax::greatest()))),
    line("gtid_subset", 2, 2, Args::Any, Some(|| Box::new(ItemFuncGtidSubset))),
    line("gtid_subtract", 2, 2, Args::Any, Some(|| Box::new(ItemFuncGtidSubtract))),
    line("hex", 1, 1, Args::Any, Some(|| Box::new(ItemFuncHex))),
    line("icu_version", 0, 0, Args::Any, None),
    line("ifnull", 2, 2, Args::Any, Some(|| Box::new(ItemFuncCoalesce("ifnull")))),
    line("inet6_aton", 1, 1, Args::Any, Some(|| Box::new(ItemFuncInet6 { to_text: false }))),
    line("inet6_ntoa", 1, 1, Args::Any, Some(|| Box::new(ItemFuncInet6 { to_text: true }))),
    line("inet_aton", 1, 1, Args::Any, Some(|| Box::new(ItemFuncInetAton))),
    line("inet_ntoa", 1, 1, Args::Any, Some(|| Box::new(ItemFuncInetNtoa))),
    line("instr", 2, 2, Args::Any, Some(|| Box::new(ItemFuncLocate { is_instr: true }))),
    line("internal_auto_increment", 9, 10, Args::Internal, None),
    line("internal_avg_row_length", 8, 9, Args::Internal, None),
    line("internal_check_time", 8, 9, Args::Internal, None),
    line("internal_checksum", 8, 9, Args::Internal, None),
    line("internal_data_free", 8, 9, Args::Internal, None),
    line("internal_data_length", 8, 9, Args::Internal, None),
    line("internal_dd_char_length", 4, 4, Args::Internal, None),
    line("internal_get_comment_or_error", 5, 5, Args::Internal, None),
    line("internal_get_dd_column_extra", 8, 8, Args::Internal, None),
    line("internal_get_enabled_role_json", 0, 0, Args::Internal, None),
    line("internal_get_hostname", 0, 1, Args::Internal, None),
    line("internal_get_mandatory_roles_json", 0, 0, Args::Internal, None),
    line("internal_get_partition_nodegroup", 1, 1, Args::Internal, None),
    line("internal_get_username", 0, 1, Args::Internal, None),
    line("internal_get_view_warning_or_error", 4, 4, Args::Internal, None),
    line("internal_index_column_cardinality", 11, 11, Args::Internal, None),
    line("internal_index_length", 8, 9, Args::Internal, None),
    line("internal_is_enabled_role", 2, 2, Args::Internal, None),
    line("internal_is_mandatory_role", 2, 2, Args::Internal, None),
    line("internal_keys_disabled", 1, 1, Args::Internal, None),
    line("internal_max_data_length", 8, 9, Args::Internal, None),
    line("internal_table_rows", 8, 9, Args::Internal, None),
    line("internal_tablespace_autoextend_size", 4, 4, Args::Internal, None),
    line("internal_tablespace_data_free", 4, 4, Args::Internal, None),
    line("internal_tablespace_extent_size", 4, 4, Args::Internal, None),
    line("internal_tablespace_extra", 4, 4, Args::Internal, None),
    line("internal_tablespace_free_extents", 4, 4, Args::Internal, None),
    line("internal_tablespace_id", 4, 4, Args::Internal, None),
    line("internal_tablespace_initial_size", 4, 4, Args::Internal, None),
    line("internal_tablespace_logfile_group_name", 4, 4, Args::Internal, None),
    line("internal_tablespace_logfile_group_number", 4, 4, Args::Internal, None),
    line("internal_tablespace_maximum_size", 4, 4, Args::Internal, None),
    line("internal_tablespace_row_format", 4, 4, Args::Internal, None),
    line("internal_tablespace_status", 4, 4, Args::Internal, None),
    line("internal_tablespace_total_extents", 4, 4, Args::Internal, None),
    line("internal_tablespace_type", 4, 4, Args::Internal, None),
    line("internal_tablespace_version", 4, 4, Args::Internal, None),
    line("internal_update_time", 8, 9, Args::Internal, None),
    line("internal_use_terminology_previous", 0, 0, Args::Internal, None),
    line("is_free_lock", 1, 1, Args::Any, Some(|| Box::new(ItemFuncUserLock("is_free_lock")))),
    line("is_ipv4", 1, 1, Args::Any, Some(|| Box::new(ItemFuncIsIp("is_ipv4")))),
    line("is_ipv4_compat", 1, 1, Args::Any, Some(|| Box::new(ItemFuncIsIp("is_ipv4_compat")))),
    line("is_ipv4_mapped", 1, 1, Args::Any, Some(|| Box::new(ItemFuncIsIp("is_ipv4_mapped")))),
    line("is_ipv6", 1, 1, Args::Any, Some(|| Box::new(ItemFuncIsIp("is_ipv6")))),
    line("is_used_lock", 1, 1, Args::Any, Some(|| Box::new(ItemFuncUserLock("is_used_lock")))),
    line("is_uuid", 1, 1, Args::Any, Some(|| Box::new(ItemFuncIsUuid))),
    line("is_visible_dd_object", 1, 3, Args::Internal, None),
    line("isnull", 1, 1, Args::Any, Some(|| Box::new(ItemFuncIsnull::new(false)))),
    line("json_array", 0, MANY, Args::Any, Some(|| Box::new(ItemJsonFunc::new(JsonKind::Array)))),
    line("json_array_append", 3, MANY, Args::Odd, Some(|| Box::new(ItemJsonFunc::new(JsonKind::ArrayAppend)))),
    line("json_array_insert", 3, MANY, Args::Odd, Some(|| Box::new(ItemJsonFunc::new(JsonKind::ArrayInsert)))),
    line("json_contains", 2, 3, Args::Any, Some(|| Box::new(ItemFuncJsonInt::new(JsonIntKind::Contains)))),
    line("json_contains_path", 3, MANY, Args::Any, Some(|| Box::new(ItemFuncJsonInt::new(JsonIntKind::ContainsPath)))),
    line("json_depth", 1, 1, Args::Any, Some(|| Box::new(ItemFuncJsonInt::new(JsonIntKind::Depth)))),
    line("json_extract", 2, MANY, Args::Any, Some(|| Box::new(ItemJsonFunc::new(JsonKind::Extract)))),
    line("json_insert", 3, MANY, Args::Odd, Some(|| Box::new(ItemJsonFunc::new(JsonKind::Insert)))),
    line("json_keys", 1, 2, Args::Any, Some(|| Box::new(ItemJsonFunc::new(JsonKind::Keys)))),
    line("json_length", 1, 2, Args::Any, Some(|| Box::new(ItemFuncJsonInt::new(JsonIntKind::Length)))),
    line("json_merge", 2, MANY, Args::Any, Some(|| Box::new(ItemJsonFunc::new(JsonKind::MergePreserve)))),
    line("json_merge_patch", 2, MANY, Args::Any, Some(|| Box::new(ItemJsonFunc::new(JsonKind::MergePatch)))),
    line("json_merge_preserve", 2, MANY, Args::Any, Some(|| Box::new(ItemJsonFunc::new(JsonKind::MergePreserve)))),
    line("json_object", 0, MANY, Args::Even, Some(|| Box::new(ItemJsonFunc::new(JsonKind::Object)))),
    line("json_overlaps", 2, 2, Args::Any, Some(|| Box::new(ItemFuncJsonInt::new(JsonIntKind::Overlaps)))),
    line("json_pretty", 1, 1, Args::Any, Some(|| Box::new(ItemFuncJsonStr(JsonStrKind::Pretty)))),
    line("json_quote", 1, 1, Args::Any, Some(|| Box::new(ItemFuncJsonStr(JsonStrKind::Quote)))),
    line("json_remove", 2, MANY, Args::Any, Some(|| Box::new(ItemJsonFunc::new(JsonKind::Remove)))),
    line("json_replace", 3, MANY, Args::Odd, Some(|| Box::new(ItemJsonFunc::new(JsonKind::Replace)))),
    line("json_schema_valid", 2, 2, Args::Any, Some(|| Box::new(ItemFuncJsonSchema::new(false)))),
    line("json_schema_validation_report", 2, 2, Args::Any, Some(|| Box::new(ItemFuncJsonSchema::new(true)))),
    line("json_search", 3, MANY, Args::Any, Some(|| Box::new(ItemJsonFunc::new(JsonKind::Search)))),
    line("json_set", 3, MANY, Args::Odd, Some(|| Box::new(ItemJsonFunc::new(JsonKind::Set)))),
    line("json_storage_free", 1, 1, Args::Any, Some(|| Box::new(ItemFuncJsonInt::new(JsonIntKind::StorageFree)))),
    line("json_storage_size", 1, 1, Args::Any, Some(|| Box::new(ItemFuncJsonInt::new(JsonIntKind::StorageSize)))),
    line("json_type", 1, 1, Args::Any, Some(|| Box::new(ItemFuncJsonStr(JsonStrKind::Type)))),
    line("json_unquote", 1, 1, Args::Any, Some(|| Box::new(ItemFuncJsonStr(JsonStrKind::Unquote)))),
    line("json_valid", 1, 1, Args::Any, Some(|| Box::new(ItemFuncJsonInt::new(JsonIntKind::Valid)))),
    line("last_day", 1, 1, Args::Any, Some(|| Box::new(ItemFuncLastDay))),
    line("last_insert_id", 0, 1, Args::Any, Some(|| Box::new(ItemFuncLastInsertId))),
    line("lcase", 1, 1, Args::Any, Some(|| Box::new(ItemStrConv { upper: false }))),
    line("least", 2, MANY, Args::Any, Some(|| Box::new(ItemFuncMinMax::least()))),
    line("length", 1, 1, Args::Any, Some(|| Box::new(ItemFuncLength))),
    line("ln", 1, 1, Args::Any, Some(|| Box::new(ItemFuncLn))),
    line("load_file", 1, 1, Args::Any, Some(|| Box::new(ItemLoadFile))),
    line("locate", 2, 3, Args::Any, Some(|| Box::new(ItemFuncLocate { is_instr: false }))),
    line("log", 1, 2, Args::Any, Some(|| Box::new(ItemFuncLog))),
    line("log10", 1, 1, Args::Any, Some(|| Box::new(ItemFuncLog10))),
    line("log2", 1, 1, Args::Any, Some(|| Box::new(ItemFuncLog2))),
    line("lower", 1, 1, Args::Any, Some(|| Box::new(ItemStrConv { upper: false }))),
    line("lpad", 3, 3, Args::Any, Some(|| Box::new(ItemFuncPad { right: false }))),
    line("ltrim", 1, 1, Args::Any, Some(|| Box::new(ItemFuncTrim(TrimMode::Ltrim)))),
    line("make_set", 2, MANY, Args::Any, Some(|| Box::new(ItemFuncMakeSet))),
    line("makedate", 2, 2, Args::Any, Some(|| Box::new(ItemFuncMakedate))),
    line("maketime", 3, 3, Args::Any, Some(|| Box::new(ItemFuncMaketime))),
    line("master_pos_wait", 2, 4, Args::Any, Some(|| Box::new(ItemSourcePosWait))),
    line("mbrcontains", 2, 2, Args::Any, None),
    line("mbrcoveredby", 2, 2, Args::Any, None),
    line("mbrcovers", 2, 2, Args::Any, None),
    line("mbrdisjoint", 2, 2, Args::Any, None),
    line("mbrequals", 2, 2, Args::Any, None),
    line("mbrintersects", 2, 2, Args::Any, None),
    line("mbroverlaps", 2, 2, Args::Any, None),
    line("mbrtouches", 2, 2, Args::Any, None),
    line("mbrwithin", 2, 2, Args::Any, None),
    line("monthname", 1, 1, Args::Any, Some(|| Box::new(ItemFuncName::new(false)))),
    line("name_const", 2, 2, Args::Any, None),
    line("nullif", 2, 2, Args::Any, Some(|| Box::<ItemFuncNullif>::default())),
    line("oct", 1, 1, Args::Any, Some(|| Box::new(ItemFuncConv))),
    line("octet_length", 1, 1, Args::Any, Some(|| Box::new(ItemFuncLength))),
    line("ord", 1, 1, Args::Any, Some(|| Box::new(ItemFuncOrd))),
    line("period_add", 2, 2, Args::Any, Some(|| Box::new(ItemFuncPeriod { diff: false }))),
    line("period_diff", 2, 2, Args::Any, Some(|| Box::new(ItemFuncPeriod { diff: true }))),
    line("pi", 0, 0, Args::Any, None),
    line("pow", 2, 2, Args::Any, Some(|| Box::new(ItemFuncPow))),
    line("power", 2, 2, Args::Any, Some(|| Box::new(ItemFuncPow))),
    line("ps_current_thread_id", 0, 0, Args::Any, Some(|| Box::new(ItemFuncPfsThreadId { current: true }))),
    line("ps_thread_id", 1, 1, Args::Any, Some(|| Box::new(ItemFuncPfsThreadId { current: false }))),
    line("quote", 1, 1, Args::Any, Some(|| Box::new(ItemFuncQuote))),
    line("radians", 1, 1, Args::Any, Some(|| Box::new(ItemFuncUnits::radians()))),
    line("rand", 0, 1, Args::Any, Some(|| Box::<ItemFuncRand>::default())),
    line("random_bytes", 1, 1, Args::Any, Some(|| Box::new(ItemFuncRandomBytes))),
    line("regexp_instr", 2, 6, Args::Any, Some(|| Box::new(ItemFuncRegexp::new(RegexpKind::Instr)))),
    line("regexp_like", 2, 3, Args::Any, Some(|| Box::new(ItemFuncRegexp::new(RegexpKind::Like)))),
    line("regexp_replace", 3, 6, Args::Any, Some(|| Box::new(ItemFuncRegexp::new(RegexpKind::Replace)))),
    line("regexp_substr", 2, 5, Args::Any, Some(|| Box::new(ItemFuncRegexp::new(RegexpKind::Substr)))),
    line("release_all_locks", 0, 0, Args::Any, Some(|| Box::new(ItemFuncUserLock("release_all_locks")))),
    line("release_lock", 1, 1, Args::Any, Some(|| Box::new(ItemFuncUserLock("release_lock")))),
    line("remove_dd_property_key", 2, 2, Args::Internal, None),
    line("reverse", 1, 1, Args::Any, Some(|| Box::new(ItemFuncReverse))),
    line("roles_graphml", 0, 0, Args::Any, None),
    line("round", 1, 2, Args::Any, Some(|| Box::new(ItemFuncRound { truncate: false }))),
    line("rpad", 3, 3, Args::Any, Some(|| Box::new(ItemFuncPad { right: true }))),
    line("rtrim", 1, 1, Args::Any, Some(|| Box::new(ItemFuncTrim(TrimMode::Rtrim)))),
    line("sec_to_time", 1, 1, Args::Any, Some(|| Box::new(ItemFuncSecToTime))),
    line("sha2", 2, 2, Args::Any, Some(|| Box::new(ItemFuncSha2))),
    line("sign", 1, 1, Args::Any, Some(|| Box::new(ItemFuncSign))),
    line("sin", 1, 1, Args::Any, Some(|| Box::new(ItemFuncSin))),
    line("sleep", 1, 1, Args::Any, Some(|| Box::new(ItemFuncSleep))),
    line("soundex", 1, 1, Args::Any, Some(|| Box::new(ItemFuncSoundex))),
    line("source_pos_wait", 2, 4, Args::Any, Some(|| Box::new(ItemSourcePosWait))),
    line("space", 1, 1, Args::Any, Some(|| Box::new(ItemFuncSpace))),
    line("sqrt", 1, 1, Args::Any, Some(|| Box::new(ItemFuncSqrt))),
    line("st_area", 1, 1, Args::Any, None),
    line("st_asbinary", 1, 2, Args::Any, None),
    line("st_asgeojson", 1, 3, Args::Any, None),
    line("st_astext", 1, 2, Args::Any, None),
    line("st_aswkb", 1, 2, Args::Any, None),
    line("st_aswkt", 1, 2, Args::Any, None),
    line("st_buffer", 2, 5, Args::Any, None),
    line("st_buffer_strategy", 1, 2, Args::Any, None),
    line("st_centroid", 1, 1, Args::Any, None),
    line("st_contains", 2, 2, Args::Any, None),
    line("st_convexhull", 1, 1, Args::Any, None),
    line("st_crosses", 2, 2, Args::Any, None),
    line("st_difference", 2, 2, Args::Any, None),
    line("st_dimension", 1, 1, Args::Any, None),
    line("st_disjoint", 2, 2, Args::Any, None),
    line("st_distance", 2, 3, Args::Any, None),
    line("st_distance_sphere", 2, 3, Args::Any, None),
    line("st_endpoint", 1, 1, Args::Any, None),
    line("st_envelope", 1, 1, Args::Any, None),
    line("st_equals", 2, 2, Args::Any, None),
    line("st_exteriorring", 1, 1, Args::Any, None),
    line("st_frechetdistance", 2, 3, Args::Any, None),
    line("st_geohash", 2, 3, Args::Any, None),
    line("st_geomcollfromtext", 1, 3, Args::Any, None),
    line("st_geomcollfromtxt", 1, 3, Args::Any, None),
    line("st_geomcollfromwkb", 1, 3, Args::Any, None),
    line("st_geometrycollectionfromtext", 1, 3, Args::Any, None),
    line("st_geometrycollectionfromwkb", 1, 3, Args::Any, None),
    line("st_geometryfromtext", 1, 3, Args::Any, None),
    line("st_geometryfromwkb", 1, 3, Args::Any, None),
    line("st_geometryn", 2, 2, Args::Any, None),
    line("st_geometrytype", 1, 1, Args::Any, None),
    line("st_geomfromgeojson", 1, 3, Args::Any, None),
    line("st_geomfromtext", 1, 3, Args::Any, None),
    line("st_geomfromwkb", 1, 3, Args::Any, None),
    line("st_hausdorffdistance", 2, 3, Args::Any, None),
    line("st_interiorringn", 2, 2, Args::Any, None),
    line("st_intersection", 2, 2, Args::Any, None),
    line("st_intersects", 2, 2, Args::Any, None),
    line("st_isclosed", 1, 1, Args::Any, None),
    line("st_isempty", 1, 1, Args::Any, None),
    line("st_issimple", 1, 1, Args::Any, None),
    line("st_isvalid", 1, 1, Args::Any, None),
    line("st_latfromgeohash", 1, 1, Args::Any, None),
    line("st_latitude", 1, 2, Args::Any, None),
    line("st_length", 1, 2, Args::Any, None),
    line("st_linefromtext", 1, 3, Args::Any, None),
    line("st_linefromwkb", 1, 3, Args::Any, None),
    line("st_lineinterpolatepoint", 2, 2, Args::Any, None),
    line("st_lineinterpolatepoints", 2, 2, Args::Any, None),
    line("st_linestringfromtext", 1, 3, Args::Any, None),
    line("st_linestringfromwkb", 1, 3, Args::Any, None),
    line("st_longfromgeohash", 1, 1, Args::Any, None),
    line("st_longitude", 1, 2, Args::Any, None),
    line("st_makeenvelope", 2, 2, Args::Any, None),
    line("st_mlinefromtext", 1, 3, Args::Any, None),
    line("st_mlinefromwkb", 1, 3, Args::Any, None),
    line("st_mpointfromtext", 1, 3, Args::Any, None),
    line("st_mpointfromwkb", 1, 3, Args::Any, None),
    line("st_mpolyfromtext", 1, 3, Args::Any, None),
    line("st_mpolyfromwkb", 1, 3, Args::Any, None),
    line("st_multilinestringfromtext", 1, 3, Args::Any, None),
    line("st_multilinestringfromwkb", 1, 3, Args::Any, None),
    line("st_multipointfromtext", 1, 3, Args::Any, None),
    line("st_multipointfromwkb", 1, 3, Args::Any, None),
    line("st_multipolygonfromtext", 1, 3, Args::Any, None),
    line("st_multipolygonfromwkb", 1, 3, Args::Any, None),
    line("st_numgeometries", 1, 1, Args::Any, None),
    line("st_numinteriorring", 1, 1, Args::Any, None),
    line("st_numinteriorrings", 1, 1, Args::Any, None),
    line("st_numpoints", 1, 1, Args::Any, None),
    line("st_overlaps", 2, 2, Args::Any, None),
    line("st_pointatdistance", 2, 2, Args::Any, None),
    line("st_pointfromgeohash", 2, 2, Args::Any, None),
    line("st_pointfromtext", 1, 3, Args::Any, None),
    line("st_pointfromwkb", 1, 3, Args::Any, None),
    line("st_pointn", 2, 2, Args::Any, None),
    line("st_polyfromtext", 1, 3, Args::Any, None),
    line("st_polyfromwkb", 1, 3, Args::Any, None),
    line("st_polygonfromtext", 1, 3, Args::Any, None),
    line("st_polygonfromwkb", 1, 3, Args::Any, None),
    line("st_simplify", 2, 2, Args::Any, None),
    line("st_srid", 1, 2, Args::Any, None),
    line("st_startpoint", 1, 1, Args::Any, None),
    line("st_swapxy", 1, 1, Args::Any, None),
    line("st_symdifference", 2, 2, Args::Any, None),
    line("st_touches", 2, 2, Args::Any, None),
    line("st_transform", 2, 2, Args::Any, None),
    line("st_union", 2, 2, Args::Any, None),
    line("st_validate", 1, 1, Args::Any, None),
    line("st_within", 2, 2, Args::Any, None),
    line("st_x", 1, 2, Args::Any, None),
    line("st_y", 1, 2, Args::Any, None),
    line("statement_digest", 1, 1, Args::Any, None),
    line("statement_digest_text", 1, 1, Args::Any, None),
    line("str_to_date", 2, 2, Args::Any, Some(|| Box::<ItemFuncStrToTemporal>::default())),
    line("strcmp", 2, 2, Args::Any, Some(|| Box::<ItemFuncStrcmp>::default())),
    line("string_to_vector", 1, 1, Args::Any, Some(|| Box::new(ItemFuncToVector))),
    line("substring_index", 3, 3, Args::Any, Some(|| Box::new(ItemFuncSubstrIndex))),
    line("subtime", 2, 2, Args::Any, Some(|| Box::new(ItemFuncAddTime { datetime: false, subtract: true }))),
    line("tan", 1, 1, Args::Any, Some(|| Box::new(ItemFuncTan))),
    line("time_format", 2, 2, Args::Any, Some(|| Box::new(ItemFuncDateFormat { is_time_format: true }))),
    line("time_to_sec", 1, 1, Args::Any, Some(|| Box::new(ItemFuncTimeToSec))),
    line("timediff", 2, 2, Args::Any, Some(|| Box::new(ItemFuncTimediff))),
    line("to_base64", 1, 1, Args::Any, Some(|| Box::new(ItemFuncToBase64))),
    line("to_days", 1, 1, Args::Any, Some(|| Box::new(ItemFuncToDays))),
    line("to_seconds", 1, 1, Args::Any, Some(|| Box::new(ItemFuncToSeconds))),
    line("to_vector", 1, 1, Args::Any, Some(|| Box::new(ItemFuncToVector))),
    line("ucase", 1, 1, Args::Any, Some(|| Box::new(ItemStrConv { upper: true }))),
    line("uncompress", 1, 1, Args::Any, Some(|| Box::new(ItemFuncUncompress))),
    line("uncompressed_length", 1, 1, Args::Any, Some(|| Box::new(ItemFuncUncompressedLength))),
    line("unhex", 1, 1, Args::Any, Some(|| Box::new(ItemFuncUnhex))),
    line("unix_timestamp", 0, 1, Args::Any, Some(|| Box::new(ItemFuncUnixTimestamp))),
    line("updatexml", 3, 3, Args::Any, Some(|| Box::new(ItemXmlStrFunc::new(true)))),
    line("upper", 1, 1, Args::Any, Some(|| Box::new(ItemStrConv { upper: true }))),
    line("uuid", 0, 0, Args::Any, Some(|| Box::new(ItemFuncUuid))),
    line("uuid_short", 0, 0, Args::Any, Some(|| Box::new(ItemFuncUuidShort))),
    line("uuid_to_bin", 1, 2, Args::Any, Some(|| Box::new(ItemFuncUuidToBin))),
    line("validate_password_strength", 1, 1, Args::Any, Some(|| Box::new(ItemFuncValidatePasswordStrength))),
    line("vector_dim", 1, 1, Args::Any, Some(|| Box::new(ItemFuncVectorDim))),
    line("vector_to_string", 1, 1, Args::Any, Some(|| Box::new(ItemFuncFromVector))),
    line("version", 0, 0, Args::Any, None),
    line("version_with_update", 0, 0, Args::Any, None),
    line("wait_for_executed_gtid_set", 1, 2, Args::Any, Some(|| Box::new(ItemWaitForExecutedGtidSet))),
    line("weekday", 1, 1, Args::Any, Some(|| Box::new(ItemFuncWeekday { odbc_type: false }))),
    line("weekofyear", 1, 1, Args::Any, Some(|| Box::new(ItemFuncWeek { with_year: false }))),
    line("yearweek", 1, 2, Args::Any, Some(|| Box::new(ItemFuncWeek { with_year: true }))),
];

/// `find_native_function_builder`
pub fn find_native_function_builder(name: &[u8]) -> Option<&'static Builder> {
    let known = |b: &Builder| b.name.bytes().cmp(name.iter().map(u8::to_ascii_lowercase));
    FUNC_ARRAY.binary_search_by(known).ok().map(|i| &FUNC_ARRAY[i])
}

/// Makes the functions that a crate above has: they read its dictionary.
pub static INTERNAL_FUNCTIONS: std::sync::OnceLock<fn(&str) -> Option<Box<dyn FuncImpl>>> = std::sync::OnceLock::new();

/// Whether the function may be called with so many arguments: MySQL knows before it looks at them. `system_view`: the statement is one of the
/// server's own views (`parsing_system_view`).
pub fn check_native(
    thd: &mut Thd,
    builder: &Builder,
    name: &[u8],
    count: usize,
    system_view: bool,
) -> Result<(), Reported> {
    if builder.args == Args::Internal && !system_view {
        return Err(thd.my_error(errors::ER_NO_ACCESS_TO_NATIVE_FCT, &[name.into()]));
    }
    let count_fits = match builder.args {
        Args::Odd => count % 2 == 1,
        Args::Even => count.is_multiple_of(2),
        _ => true,
    };
    if !(builder.min_args..=builder.max_args).contains(&count) || !count_fits {
        return Err(thd.my_error(errors::ER_WRONG_PARAMCOUNT_TO_NATIVE_FCT, &[name.into()]));
    }
    Ok(())
}

/// `Create_func::create_func`: a call of the function, not resolved.
pub fn create_native(
    cx: &mut ResolveContext,
    builder: &Builder,
    name: &[u8],
    args: &[ItemId],
) -> Result<ItemId, Reported> {
    if builder.name == "name_const" {
        return cx.name_const(args[0], args[1]);
    }
    if builder.name == "pi" {
        let mut pi = Item::float(std::f64::consts::PI, 6, 8);
        if let ItemKind::Literal(l) = &mut pi.kind {
            l.presentation = Some(b"pi()"[..].into());
        }
        return Ok(cx.items.add(pi));
    }
    if let Some(value) = static_string(builder.name) {
        let mut item = Item::string(value, strings::my_charset_utf8mb3_general_ci, Derivation::Sysconst);
        item.base.item_name = ItemName::default();
        if let ItemKind::Literal(l) = &mut item.kind {
            l.presentation = Some(format!("{}()", builder.name).into_bytes().into());
        }
        return Ok(cx.items.add(item));
    }
    if builder.name == "datediff" {
        let days = [args[0], args[1]].map(|a| cx.items.add(Item::func(Box::new(ItemFuncToDays), [a])));
        return Ok(cx.items.add(Item::func(Box::new(ItemFuncMinus), days)));
    }
    let internal = || INTERNAL_FUNCTIONS.get().and_then(|make| make(builder.name));
    let geometry = || crate::item_geofunc::make(builder.name, args.len());
    let Some(imp) = builder.make.map(|make| make()).or_else(geometry).or_else(internal) else {
        return Err(cx.thd.my_error(errors::ER_NOT_SUPPORTED_YET, &[name.into()]));
    };
    let mut args = args.to_vec();
    if let Some(base) = [("bin", 2), ("oct", 8)].iter().find(|b| b.0 == builder.name) {
        args.push(cx.items.add(Item::int(10, false, 2)));
        args.push(cx.items.add(Item::int(base.1, false, 1)));
    }
    match (builder.name, &args[..]) {
        ("weekofyear", _) => args.push(cx.items.add(Item::int(3, false, 1))),
        ("yearweek", [_]) => args.push(cx.items.add(Item::int(0, false, 1))),
        ("from_unixtime", &[time, format]) => {
            let time = cx.items.add(Item::func(imp, [time]));
            let format_func = Box::new(ItemFuncDateFormat { is_time_format: false });
            return Ok(cx.items.add(Item::func(format_func, [time, format])));
        }
        _ => {}
    }
    match (builder.name, &args[..]) {
        // `Json_length_instantiator`: of a part of the document.
        ("json_length", &[doc, path]) => {
            let extract = Box::new(ItemJsonFunc::new(JsonKind::Extract));
            args = vec![cx.items.add(Item::func(extract, [doc, path]))];
        }
        ("json_merge", _) if !cx.thd.is_resolved_again => {
            let values = ["JSON_MERGE".into(), "JSON_MERGE_PRESERVE/JSON_MERGE_PATCH".into()];
            cx.thd
                .push_warning(session::Severity::Warning, errors::ER_WARN_DEPRECATED_SYNTAX, &values);
        }
        ("found_rows", _) if !cx.thd.is_resolved_again => {
            let text = errors::text_in(errors::ER_WARN_DEPRECATED_FOUND_ROWS, cx.thd.message_language);
            let (severity, code) = (session::Severity::Warning, errors::ER_WARN_DEPRECATED_SYNTAX);
            cx.thd.push_warning_text(severity, code, text.into());
        }
        _ => {}
    }
    if builder.name == "locate" {
        args.swap(0, 1);
    }
    if builder.name == "round" && args.len() == 1 {
        args.push(cx.items.add(Item::int(0, false, 1)));
    }
    Ok(cx.items.add(Item::func(imp, args)))
}

/// `Item_static_string_func`: a function whose value never changes.
fn static_string(name: &str) -> Option<Vec<u8>> {
    match name {
        "version" => session::GLOBAL.version.get().map(|v| v.to_vec()),
        "icu_version" => Some(b"77.1".to_vec()),
        _ => None,
    }
}

/// `create_temporal_literal`: `DATE'2020-01-01'` and the like; `data_type` is DATE, TIME or DATETIME. A text that is none is an error.
pub fn create_temporal_literal(thd: &mut Thd, text: &SqlString, data_type: FieldType) -> Result<Item, Reported> {
    let mut dt = MysqlTime::ZERO_DATETIME;
    let mut status = MysqlTimeStatus::default();
    let failed = if data_type == FieldType::Time {
        str_to_time(text.as_bytes(), text.charset(), &mut dt, 0, &mut status)
    } else {
        let failed = str_to_datetime(
            text.as_bytes(),
            text.charset(),
            &mut dt,
            datetime_conversion_flags(thd),
            &mut status,
        );
        propagate_datetime_overflow(thd, &mut status.warnings);
        failed
    };
    let (fits, name) = match data_type {
        FieldType::Date => (dt.time_type == TimestampType::Date, "DATE"),
        FieldType::Time => (dt.time_type == TimestampType::Time, "TIME"),
        _ => (
            matches!(dt.time_type, TimestampType::Datetime | TimestampType::DatetimeTz),
            "DATETIME",
        ),
    };
    if failed || !fits || status.warnings != 0 {
        let shown = ErrConvString::from_bytes(text.as_bytes(), text.charset());
        return Err(thd.my_error(errors::ER_WRONG_VALUE, &[name.into(), shown.as_bytes().into()]));
    }
    check_deprecated_datetime_format(thd, text.charset(), &mut status);
    let fsp = status.fractional_digits.min(6) as u8;
    let value = match data_type {
        FieldType::Date => CachedValue::Date(DateVal::from(&dt)),
        FieldType::Time => CachedValue::Time(TimeVal::from(&dt)),
        _ => {
            convert_time_zone_displacement(thd, &mut dt)?;
            CachedValue::Datetime(dt)
        }
    };
    Ok(Item::temporal_literal(value, fsp))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_sorted() {
        assert!(FUNC_ARRAY.windows(2).all(|w| w[0].name < w[1].name));
        assert!(find_native_function_builder(b"StrCmp").is_some());
    }
}
