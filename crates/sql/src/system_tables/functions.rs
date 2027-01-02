// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item_func.cc, sql/item_strfunc.cc, sql/item_timefunc.cc (the functions of SQL_FN_INTERNAL),
// sql/dd/info_schema/table_stats.cc, sql/dd/info_schema/tablespace_stats.cc.

//! The functions that only the views in `information_schema` may call.

use crate::handler::ha_resolve_by_name_raw;
use crate::mdl::MdlType;
use crate::sql_base::{OpenedTable, close_table, open_base_table};
use crate::sql_show::ha_row_type;
use crate::table::TableName;
use ::auth::{CheckDb, GrantInfo, RoutineType};
use dd::dd_table_share::{dd_get_old_field_type, dd_get_old_row_format};
use dd::{EnumColumnTypes, EnumRowFormat, Properties};
use errors::*;
use handler::*;
use item::{Base, DTCollation, EvalContext, FuncImpl, ItemBase, ItemId, ResolveContext, Val};
use mysys::DatetimeVal;
use session::auth_acls::*;
use session::security_ctx::AuthId;
use session::{Reported, Severity, Slot, Sqlcom, Thd};
use strings::{SqlString, my_charset_utf8mb3_general_ci as system_charset_info};

type Args<'a> = &'a [ItemId];

/// What a function gives, and how it is computed.
#[derive(Clone, Copy)]
enum Compute {
    Int(fn(&mut EvalContext, Args) -> Val<i64>),
    /// A text of so many characters at most.
    Text(u32, fn(&mut EvalContext, Args) -> Val<Vec<u8>>),
    Time(fn(&mut EvalContext, Args) -> Val<u64>),
}

struct Function {
    name: &'static str,
    nullable: bool,
    compute: Compute,
}

#[derive(Clone)]
struct ItemFuncInternal(&'static Function);

impl FuncImpl for ItemFuncInternal {
    fn func_name(&self) -> &'static str {
        self.0.name
    }
    fn base(&self) -> Base {
        match self.0.compute {
            Compute::Int(_) => Base::Int,
            Compute::Text(..) => Base::Str,
            Compute::Time(_) => Base::Datetime,
        }
    }
    item::func_boilerplate!();

    fn null_on_null(&self) -> bool {
        false
    }
    fn is_non_const_over_literals(&self) -> bool {
        true
    }
    fn resolve_type(&mut self, _: &mut ResolveContext, me: &mut ItemBase, _: &mut [ItemId]) -> Result<(), Reported> {
        if let Compute::Text(length, _) = self.0.compute {
            me.collation = DTCollation::new(system_charset_info, handler::Derivation::Coercible);
            me.set_data_type_string_32(length);
        }
        me.nullable = self.0.nullable;
        Ok(())
    }
    fn int_op(&self, cx: &mut EvalContext, _: &ItemBase, args: Args) -> Val<i64> {
        match self.0.compute {
            Compute::Int(f) => f(cx, args),
            _ => unreachable!("its base is Int"),
        }
    }
    fn str_op(&self, cx: &mut EvalContext, _: &ItemBase, args: Args, out: &mut SqlString) -> Val<()> {
        match self.0.compute {
            Compute::Text(_, f) => Ok(f(cx, args)?.map(|text| out.copy_from(&text, system_charset_info))),
            _ => unreachable!("its base is Str"),
        }
    }
    fn datetime_op(&self, cx: &mut EvalContext, _: &ItemBase, args: Args, _: u32) -> Val<DatetimeVal> {
        match self.0.compute {
            Compute::Time(f) => {
                let seconds = f(cx, args)?;
                let tz = cx.thd.time_zone();
                Ok(seconds.map(|s| tz.gmt_sec_to_TIME(s as i64)))
            }
            _ => unreachable!("its base is Datetime"),
        }
    }
}

/// `create_native` asks here for a function that `item` does not have.
pub fn make(name: &str) -> Option<Box<dyn FuncImpl>> {
    let function = FUNCTIONS.iter().find(|f| f.name == name)?;
    Some(Box::new(ItemFuncInternal(function)))
}

fn text(cx: &mut EvalContext, arg: ItemId) -> Val<String> {
    let mut out = SqlString::default();
    let value = cx.val_str(arg, &mut out)?;
    Ok(value.map(|()| String::from_utf8_lossy(out.as_bytes()).into_owned()))
}

fn uint(cx: &mut EvalContext, arg: ItemId) -> Val<u64> {
    Ok(cx.val_int(arg)?.map(|v| v as u64))
}

fn properties(cx: &mut EvalContext, arg: ItemId) -> Val<Properties> {
    Ok(text(cx, arg)?.and_then(|text| Properties::parse(&text)))
}

/// The texts of the arguments, unless one is NULL.
fn names<const N: usize>(cx: &mut EvalContext, args: Args) -> Val<[String; N]> {
    let mut names = [const { String::new() }; N];
    for (name, &arg) in names.iter_mut().zip(args) {
        let Some(value) = text(cx, arg)? else {
            return Ok(None);
        };
        *name = value;
    }
    Ok(Some(names))
}

fn is_infoschema(db: &str) -> bool {
    db.eq_ignore_ascii_case("information_schema")
}

/// `USER@HOST`, as the dictionary's views give a definer
fn account(definer: &str) -> AuthId {
    let (user, host) = definer.rsplit_once('@').unwrap_or((definer, ""));
    AuthId::new(user, host)
}

fn can_access_database(cx: &mut EvalContext, args: Args) -> Val<i64> {
    let Some([db]) = names(cx, args)? else { return Ok(None) };
    let (ctx, name) = (&cx.thd.security_ctx, db.as_bytes());
    let sees = ctx.skip_grants
        || is_infoschema(&db)
        || db.eq_ignore_ascii_case("performance_schema")
        || ctx.master_access_on(name) & (DB_OP_ACLS | SHOW_DB_ACL) != 0
        || ::auth::acl_read().is_some_and(|acl| acl.db_access(ctx, name, false) != 0)
        || ::auth::check_grant_db(ctx, name);
    Ok(Some(sees.into()))
}

/// The first half of `check_table_and_trigger_access`
fn access_in(thd: &Thd, db: &str) -> Option<u64> {
    ::auth::may_access(thd, SELECT_ACL, CheckDb::Name(db.as_bytes()), false)
}

fn can_access_table(cx: &mut EvalContext, args: Args) -> Val<i64> {
    let Some([db, name]) = names(cx, args)? else {
        return Ok(None);
    };
    let sees = is_infoschema(&db)
        || access_in(cx.thd, &db).is_some_and(|access| {
            let any = || ::auth::may_access_table(cx.thd, TABLE_OP_ACLS, db.as_bytes(), name.as_bytes(), true);
            access & TABLE_OP_ACLS != 0 || any().is_some()
        });
    Ok(Some(sees.into()))
}

fn can_access_trigger(cx: &mut EvalContext, args: Args) -> Val<i64> {
    let Some([db, name]) = names(cx, args)? else {
        return Ok(None);
    };
    let may = || ::auth::may_access_table(cx.thd, TRIGGER_ACL, db.as_bytes(), name.as_bytes(), false).is_some();
    Ok(Some(
        (is_infoschema(&db) || access_in(cx.thd, &db).is_some() && may()).into(),
    ))
}

fn can_access_column(cx: &mut EvalContext, args: Args) -> Val<i64> {
    let Some([db, name, column]) = names(cx, args)? else {
        return Ok(None);
    };
    let sees = is_infoschema(&db)
        || access_in(cx.thd, &db).is_some_and(|privilege| {
            let (ctx, grant) = (&cx.thd.security_ctx, GrantInfo { privilege });
            let on = ::auth::get_column_grant(ctx, grant, db.as_bytes(), name.as_bytes(), column.as_bytes());
            on & COL_ACLS != 0
        });
    Ok(Some(sees.into()))
}

fn can_access_routine(cx: &mut EvalContext, args: Args) -> Val<i64> {
    let (Some([db, name, kind, definer]), Some(wants_full)) = (names(cx, args)?, cx.val_int(args[4])?) else {
        return Ok(None);
    };
    if is_infoschema(&db) || db.eq_ignore_ascii_case("sys") {
        return Ok(Some(1));
    }
    let kind = match &kind[..] {
        "PROCEDURE" => RoutineType::Procedure,
        _ => RoutineType::Function,
    };
    let full = ::auth::has_full_view_routine_access(&cx.thd.security_ctx, db.as_bytes(), &account(&definer));
    let sees = full
        || wants_full == 0 && ::auth::has_partial_view_routine_access(cx.thd, db.as_bytes(), name.as_bytes(), kind);
    Ok(Some(sees.into()))
}

fn can_access_event(cx: &mut EvalContext, args: Args) -> Val<i64> {
    let Some([db]) = names(cx, args)? else { return Ok(None) };
    let may = || ::auth::may_access(cx.thd, EVENT_ACL, CheckDb::Name(db.as_bytes()), false).is_some();
    Ok(Some((is_infoschema(&db) || may()).into()))
}

/// `acl_can_access_user`
fn can_access_user(cx: &mut EvalContext, args: Args) -> Val<i64> {
    let Some([user, host]) = names(cx, args)? else {
        return Ok(None);
    };
    let id = AuthId::new(user, host);
    let (thd, mysql) = (&*cx.thd, CheckDb::Name(b"mysql"));
    let sees = thd.security_ctx.skip_grants
        || ::auth::is_priv_user(&thd.security_ctx, &id)
        || [UPDATE_ACL, SELECT_ACL]
            .into_iter()
            .any(|acl| ::auth::may_access(thd, acl, mysql, true).is_some())
        || thd.security_ctx.check_access(CREATE_USER_ACL)
            && ::auth::acl_read()
                .is_some_and(|acl| ::auth::may_operate_with(&thd.security_ctx, &acl, &id, "SYSTEM_USER", false));
    Ok(Some(sees.into()))
}

/// The groups that there are: of the system, and of the users
fn can_access_resource_group(cx: &mut EvalContext, args: Args) -> Val<i64> {
    let Some([name]) = names(cx, args)? else {
        return Ok(None);
    };
    let ctx = &cx.thd.security_ctx;
    let admin = ctx.check_access(SUPER_ACL) || ctx.has_global_grant("RESOURCE_GROUP_ADMIN");
    let is_user = !name.eq_ignore_ascii_case("SYS_default");
    Ok(Some(
        (admin || is_user && ctx.has_global_grant("RESOURCE_GROUP_USER")).into(),
    ))
}

fn null(_: &mut EvalContext, _: Args) -> Val<i64> {
    Ok(None)
}

fn null_text(_: &mut EvalContext, _: Args) -> Val<Vec<u8>> {
    Ok(None)
}

fn roles_json(roles: &[AuthId]) -> Vec<u8> {
    let text = |name: &[u8]| String::from_utf8_lossy(name).into_owned();
    let one = |id: &AuthId| {
        let (user, host) = (text(&id.user), text(&id.host));
        format!(r#"{{"ROLE_NAME":"{user}","ROLE_HOST":"{host}"}}"#)
    };
    let all: Vec<String> = roles.iter().map(one).collect();
    format!("[{}]", all.join(",")).into_bytes()
}

fn enabled_roles_json(cx: &mut EvalContext, _: Args) -> Val<Vec<u8>> {
    Ok(Some(roles_json(&cx.thd.security_ctx.active_roles)))
}

fn mandatory_roles() -> Vec<AuthId> {
    ::auth::acl_read().map_or(Vec::new(), |acl| acl.mandatory_roles())
}

fn mandatory_roles_json(_: &mut EvalContext, _: Args) -> Val<Vec<u8>> {
    Ok(Some(roles_json(&mandatory_roles())))
}

/// `calculate_graphml`
fn roles_graphml(cx: &mut EvalContext, _: Args) -> Val<Vec<u8>> {
    let ctx = &cx.thd.security_ctx;
    let may = !ctx.skip_grants && (ctx.has_global_grant("ROLE_ADMIN") || ctx.check_access(SUPER_ACL));
    Ok(Some(match ::auth::acl_read().filter(|_| may) {
        Some(acl) => ::auth::roles_graphml(&acl),
        None => br#"<?xml version="1.0" encoding="UTF-8"?><graphml />"#.to_vec(),
    }))
}

fn is_enabled_role(cx: &mut EvalContext, args: Args) -> Val<i64> {
    let Some([user, host]) = names(cx, args)? else {
        return Ok(None);
    };
    Ok(Some(
        cx.thd
            .main_security_ctx()
            .active_roles
            .contains(&AuthId::new(user, host))
            .into(),
    ))
}

fn is_mandatory_role(cx: &mut EvalContext, args: Args) -> Val<i64> {
    let id = names(cx, args)?;
    Ok(id.map(|[user, host]| mandatory_roles().contains(&AuthId::new(user, host)).into()))
}

fn can_access_view(cx: &mut EvalContext, args: Args) -> Val<i64> {
    let Some([db, name, definer]) = names(cx, args)? else {
        return Ok(None);
    };
    let Some(options) = properties(cx, args[3])? else {
        return Ok(None);
    };
    if is_infoschema(&db) || db.eq_ignore_ascii_case("sys") {
        return Ok(Some(1));
    }
    if options.get_bool("view_valid") == Some(false) {
        push_view_warning_or_error(cx, &db, &name);
    }
    let sees = ::auth::is_priv_user(&cx.thd.security_ctx, &account(&definer))
        || ::auth::may_access_table(
            cx.thd,
            SHOW_VIEW_ACL | SELECT_ACL,
            db.as_bytes(),
            name.as_bytes(),
            false,
        )
        .is_some();
    Ok(Some(sees.into()))
}

/// `push_view_warning_or_error`: the text of it.
fn push_view_warning_or_error(cx: &mut EvalContext, db: &str, view_name: &str) -> Vec<u8> {
    let args = [db.into(), view_name.into()];
    if cx.thd.slot::<TableStatistics>().sql_command == Sqlcom::ShowFields {
        cx.thd.my_error(ER_VIEW_INVALID, &args);
    } else {
        cx.thd.push_warning(Severity::Warning, ER_VIEW_INVALID, &args);
    }
    session::message(ER_VIEW_INVALID, cx.thd.message_language, &args)
}

fn is_visible_dd_object(cx: &mut EvalContext, args: Args) -> Val<i64> {
    let Some(hidden) = cx.val_int(args[0])? else {
        return Ok(None);
    };
    let is_extended = cx.thd.slot::<TableStatistics>().extended_show;
    // HT_VISIBLE, HT_HIDDEN_DDL
    let show_table = hidden == 1 || is_extended && hidden == 4;
    if args.len() == 1 || !show_table {
        return Ok(Some(show_table.into()));
    }
    if args.len() == 3 && !cx.thd.variables.show_gipk_in_create_table_and_information_schema {
        let options = properties(cx, args[2])?;
        if options.is_some_and(|p| p.get_bool("gipk") == Some(true)) {
            return Ok(Some(0));
        }
    }
    let is_hidden = cx.val_int(args[1])?.unwrap_or(0) != 0;
    Ok(Some((is_extended || !is_hidden).into()))
}

fn keys_disabled(cx: &mut EvalContext, args: Args) -> Val<i64> {
    let options = properties(cx, args[0])?.unwrap_or_default();
    Ok(Some(options.get("keys_disabled").unwrap_or(0)))
}

/// `Table_statistics`: what an engine says of a table. The columns of one row ask for it one after the other, so it is kept for the next.
#[derive(Default)]
pub struct TableStatistics {
    /// `lex->sql_command` and `lex->m_extended_show` of the statement that runs.
    pub sql_command: Sqlcom,
    pub extended_show: bool,
    /// The temporary table that SHOW COLUMNS or SHOW INDEX is about
    pub temporary: Option<TableName>,
    query_id: u64,
    key: Option<(String, String, Option<String>)>,
    stats: Option<HaStatistics>,
    /// The keys by name, with the rows for each value of their parts.
    keys: Vec<(String, Vec<f32>)>,
    error: Vec<u8>,
}

impl Slot for TableStatistics {}

/// Fills the slot with the statistics of a table. `read_stat_by_open_table`
fn read_stat(thd: &mut Thd, db: &str, table_name: &str, partition: Option<&str>) {
    let query_id = thd.query_id;
    let slot = thd.slot::<TableStatistics>();
    let is_this =
        |(d, t, p): &(String, String, Option<String>)| d == db && t == table_name && p.as_deref() == partition;
    if slot.query_id == query_id && slot.key.as_ref().is_some_and(is_this) {
        return;
    }
    (slot.query_id, slot.key) = (
        query_id,
        Some((db.into(), table_name.into(), partition.map(Into::into))),
    );
    (slot.stats, slot.keys) = (None, Vec::new());
    slot.error.clear();
    let name = TableName {
        db: db.into(),
        table_name: table_name.into(),
    };
    let conditions = thd.da().conditions.len();
    let read = open_base_table(thd, &name, MdlType::SharedHighPrio).and_then(|opened| {
        let OpenedTable::Table(mut table) = opened else {
            return Ok(());
        };
        let mut flags =
            HA_STATUS_VARIABLE | HA_STATUS_TIME | HA_STATUS_VARIABLE_EXTRA | HA_STATUS_AUTO | HA_STATUS_CONST;
        // `get_dynamic_partition_info`
        if let (Some(part_info), Some(name)) = (&mut table.part_info, partition) {
            let _ = part_info.set_read_partitions(&[name.to_owned()]);
            flags |= HA_STATUS_NO_LOCK;
        }
        let read = match table.info(thd, flags) {
            Ok(()) => Ok(()),
            Err(error) => Err(table.print_error(thd, error)),
        };
        let stats = table.file.stats().clone();
        let names = table.share.keys.iter().map(|key| key.name.to_string());
        let keys = names.zip(stats.rec_per_key.iter().cloned()).collect();
        close_table(thd, table);
        let slot = thd.slot::<TableStatistics>();
        (slot.stats, slot.keys) = (Some(stats), keys);
        read
    });
    if read.is_err() {
        thd.slot::<TableStatistics>().error = error_to_warning(thd, conditions);
    }
}

/// An error of an engine, raised after the first `conditions`, ends no query on these views. Returns its text.
fn error_to_warning(thd: &mut Thd, conditions: usize) -> Vec<u8> {
    let condition = thd.da().error().map(|e| (e.mysql_errno, e.message_text.clone()));
    thd.da().reset_status();
    thd.da().conditions.truncate(conditions);
    let (code, message) = condition.unwrap_or_default();
    if !matches!(code, 0 | ER_NO_SUCH_TABLE | ER_WRONG_OBJECT) {
        thd.raise(session::SqlCondition::new(code, Severity::Warning, message.clone()));
    }
    message
}

/// `Tablespace_statistics`: as `TableStatistics`, of a file of a tablespace; no `stats` after an error
#[derive(Default)]
struct TablespaceStatistics {
    query_id: u64,
    key: Option<(String, String)>,
    stats: Option<HaTablespaceStatistics>,
}

impl Slot for TablespaceStatistics {}

/// `retrieve_tablespace_statistics`
fn tablespace_statistic<R>(cx: &mut EvalContext, args: Args, f: impl FnOnce(&HaTablespaceStatistics) -> R) -> Val<R> {
    let Some([name, file, engine]) = names(cx, args)? else {
        return Ok(None);
    };
    let private_data = properties(cx, args[3])?.unwrap_or_default();
    let thd = &mut *cx.thd;
    let query_id = thd.query_id;
    let slot = thd.slot::<TablespaceStatistics>();
    let is_this = |(n, f): &(String, String)| *n == name && *f == file;
    if slot.query_id != query_id || !slot.key.as_ref().is_some_and(is_this) {
        let conditions = thd.da().conditions.len();
        let read = match ha_resolve_by_name_raw(&engine) {
            None => Err(thd.my_error(ER_UNKNOWN_STORAGE_ENGINE, &[engine.as_str().into()])),
            Some(hton) => match hton.get_tablespace_statistics(thd, &name, &file, &private_data) {
                Ok(None) => {
                    let args = [engine.as_str().into()];
                    Err(thd.my_error(ER_NOT_IMPLEMENTED_GET_TABLESPACE_STATISTICS, &args))
                }
                read => read,
            },
        };
        if read.is_err() {
            error_to_warning(thd, conditions);
        }
        *thd.slot::<TablespaceStatistics>() = TablespaceStatistics {
            query_id,
            key: Some((name, file)),
            stats: read.ok().flatten(),
        };
    }
    Ok(thd.slot::<TablespaceStatistics>().stats.as_ref().map(f))
}

fn tablespace_id(cx: &mut EvalContext, args: Args) -> Val<i64> {
    tablespace_statistic(cx, args, |s| s.id as i64)
}

fn tablespace_type(cx: &mut EvalContext, args: Args) -> Val<Vec<u8>> {
    tablespace_statistic(cx, args, |s| s.type_.into())
}

fn tablespace_free_extents(cx: &mut EvalContext, args: Args) -> Val<i64> {
    tablespace_statistic(cx, args, |s| s.free_extents as i64)
}

fn tablespace_total_extents(cx: &mut EvalContext, args: Args) -> Val<i64> {
    tablespace_statistic(cx, args, |s| s.total_extents as i64)
}

fn tablespace_extent_size(cx: &mut EvalContext, args: Args) -> Val<i64> {
    tablespace_statistic(cx, args, |s| s.extent_size as i64)
}

fn tablespace_initial_size(cx: &mut EvalContext, args: Args) -> Val<i64> {
    tablespace_statistic(cx, args, |s| s.initial_size as i64)
}

fn tablespace_maximum_size(cx: &mut EvalContext, args: Args) -> Val<i64> {
    let size = tablespace_statistic(cx, args, |s| s.maximum_size)?;
    Ok(size.filter(|&n| n != u64::MAX).map(|n| n as i64))
}

fn tablespace_autoextend_size(cx: &mut EvalContext, args: Args) -> Val<i64> {
    tablespace_statistic(cx, args, |s| s.autoextend_size as i64)
}

fn tablespace_data_free(cx: &mut EvalContext, args: Args) -> Val<i64> {
    tablespace_statistic(cx, args, |s| s.data_free as i64)
}

fn tablespace_status(cx: &mut EvalContext, args: Args) -> Val<Vec<u8>> {
    tablespace_statistic(cx, args, |s| s.status.into())
}

/// `get_table_statistics`; `None`: the table is not to be seen.
fn statistic<R>(cx: &mut EvalContext, args: Args, f: impl FnOnce(&HaStatistics) -> R) -> Val<Option<R>> {
    let (Some(db), Some(table)) = (text(cx, args[0])?, text(cx, args[1])?) else {
        return Ok(None);
    };
    let is_hidden = cx.val_int(args[4])?.unwrap_or(0) != 0;
    if text(cx, args[2])?.is_none() || is_hidden {
        return Ok(None);
    }
    if db.eq_ignore_ascii_case("information_schema") {
        return Ok(Some(None));
    }
    let partition = match args.get(8) {
        Some(&partition) => text(cx, partition)?,
        None => None,
    };
    read_stat(cx.thd, &db, &table, partition.as_deref());
    Ok(Some(cx.thd.slot::<TableStatistics>().stats.as_ref().map(f)))
}

fn number(cx: &mut EvalContext, args: Args, f: impl FnOnce(&HaStatistics) -> u64) -> Val<u64> {
    Ok(statistic(cx, args, f)?.map(|n| n.unwrap_or(0)))
}

fn table_rows(cx: &mut EvalContext, args: Args) -> Val<i64> {
    let rows = number(cx, args, |s| s.records)?;
    Ok(rows.filter(|&n| n != HA_POS_ERROR).map(|n| n as i64))
}

fn data_free(cx: &mut EvalContext, args: Args) -> Val<i64> {
    let free = number(cx, args, |s| s.delete_length)?;
    Ok(free.filter(|&n| n != u64::MAX).map(|n| n as i64))
}

fn auto_increment(cx: &mut EvalContext, args: Args) -> Val<i64> {
    let next = number(cx, args, |s| s.auto_increment_value)?;
    Ok(next.filter(|&n| n > 0).map(|n| n as i64))
}

fn avg_row_length(cx: &mut EvalContext, args: Args) -> Val<i64> {
    Ok(number(cx, args, |s| s.mean_rec_length.into())?.map(|n| n as i64))
}

fn data_length(cx: &mut EvalContext, args: Args) -> Val<i64> {
    Ok(number(cx, args, |s| s.data_file_length)?.map(|n| n as i64))
}

fn max_data_length(cx: &mut EvalContext, args: Args) -> Val<i64> {
    Ok(number(cx, args, |s| s.max_data_file_length)?.map(|n| n as i64))
}

fn index_length(cx: &mut EvalContext, args: Args) -> Val<i64> {
    Ok(number(cx, args, |s| s.index_file_length)?.map(|n| n as i64))
}

fn update_time(cx: &mut EvalContext, args: Args) -> Val<u64> {
    let time = statistic(cx, args, |s| s.update_time)?.flatten().flatten();
    Ok(time.filter(|&t| t > 0).map(|t| t as u64))
}

fn check_time(cx: &mut EvalContext, args: Args) -> Val<u64> {
    let time = statistic(cx, args, |s| s.check_time)?.flatten().flatten();
    Ok(time.filter(|&t| t > 0).map(|t| t as u64))
}

fn index_column_cardinality(cx: &mut EvalContext, args: Args) -> Val<i64> {
    let (db, table, index) = (text(cx, args[0])?, text(cx, args[1])?, text(cx, args[2])?);
    let (Some(db), Some(table), Some(index)) = (db, table, index) else {
        return Ok(None);
    };
    let part = uint(cx, args[5])?;
    let is_hidden = cx.val_int(args[8])?;
    let (Some(part), Some(0)) = (part, is_hidden) else {
        return Ok(None);
    };
    read_stat(cx.thd, &db, &table, None);
    let slot = cx.thd.slot::<TableStatistics>();
    let key = slot.keys.iter().find(|(name, _)| name.eq_ignore_ascii_case(&index));
    let rows = key
        .and_then(|(_, parts)| parts.get(part as usize - 1))
        .filter(|&&n| n > 0.0);
    let records = slot.stats.as_ref().map_or(0, |s| s.records);
    Ok(rows.map(|&n| (records as f64 / f64::from(n)).round() as i64))
}

fn dd_char_length(cx: &mut EvalContext, args: Args) -> Val<i64> {
    let column_type = uint(cx, args[0])?.and_then(EnumColumnTypes::from_number);
    let length = cx.val_int(args[1])?;
    let charset = text(cx, args[2])?.and_then(|name| strings::find_by_name(name.as_bytes()));
    let in_bytes = cx.val_int(args[3])?;
    let (Some(column_type), Some(length), Some(cs), Some(in_bytes)) = (column_type, length, charset, in_bytes) else {
        return Ok(None);
    };
    let field_type = dd_get_old_field_type(column_type);
    let length = match field_type {
        FieldType::Vector => return Ok(Some(length)),
        FieldType::Blob => 65_535,
        FieldType::TinyBlob => 255,
        FieldType::MediumBlob => 16_777_215,
        FieldType::LongBlob => 4_294_967_295,
        FieldType::Geometry | FieldType::Json if field_type.is_blob() => length,
        FieldType::Enum | FieldType::Set | FieldType::Varchar | FieldType::String => length,
        _ => return Ok(None),
    };
    let divisor = match (in_bytes != 0, field_type.is_blob()) {
        (true, _) => 1,
        (false, true) => cs.mbminlen,
        (false, false) => cs.mbmaxlen,
    };
    Ok(Some(length / i64::from(divisor)))
}

fn get_view_warning_or_error(cx: &mut EvalContext, args: Args) -> Val<i64> {
    let (db, name, table_type) = (text(cx, args[0])?, text(cx, args[1])?, text(cx, args[2])?);
    let (Some(db), Some(name), Some(table_type)) = (db, name, table_type) else {
        return Ok(Some(0));
    };
    let options = properties(cx, args[3])?;
    if table_type == "VIEW" && options.is_some_and(|p| p.get_bool("view_valid") == Some(false)) {
        push_view_warning_or_error(cx, &db, &name);
        cx.thd.check_error()?;
        return Ok(Some(0));
    }
    Ok(Some(1))
}

fn index_sub_part_length(cx: &mut EvalContext, args: Args) -> Val<i64> {
    let part_length = uint(cx, args[0])?;
    let column_type = uint(cx, args[1])?.and_then(EnumColumnTypes::from_number);
    let (column_length, collation) = (uint(cx, args[2])?, uint(cx, args[3])?);
    let index_type = uint(cx, args[4])?;
    let (Some(part_length), Some(column_type), Some(column_length), Some(collation), Some(index_type)) =
        (part_length, column_type, column_length, collation, index_type)
    else {
        return Ok(None);
    };
    let field_type = dd_get_old_field_type(column_type);
    if !field_type.can_have_key_part() {
        return Ok(None);
    }
    let whole = calc_key_length(field_type, column_length as u32, 0, false, 0);
    let mbmaxlen = strings::find_by_id(collation as u32).map_or(1, |cs| cs.mbmaxlen);
    // IT_FULLTEXT
    let is_part = index_type != 4 && part_length != u64::from(whole);
    Ok(is_part.then_some((part_length / u64::from(mbmaxlen)) as i64))
}

fn use_terminology_previous(cx: &mut EvalContext, _: Args) -> Val<i64> {
    // NONE is 0, BEFORE_8_2_0 is 2.
    let version = cx.thd.variables.terminology_use_previous;
    Ok(Some((1..=2).contains(&version).into()))
}

/// `get_dd_column_privileges`
fn column_privileges(cx: &mut EvalContext, args: Args) -> Val<Vec<u8>> {
    let Some([db, table, column]) = names(cx, args)? else {
        return Ok(Some(Vec::new()));
    };
    if is_infoschema(&db) {
        return Ok(Some(b"select".to_vec()));
    }
    let (ctx, db, table) = (&cx.thd.security_ctx, db.as_bytes(), table.as_bytes());
    let grant = ::auth::fill_effective_table_privileges(ctx, db, table);
    let rights = ::auth::get_column_grant(ctx, grant, db, table, column.as_bytes());
    Ok(Some(names_of_column_acls(rights).into_bytes()))
}

/// The privileges on a column by their names
pub(super) fn names_of_column_acls(rights: u64) -> String {
    let all = [
        (SELECT_ACL, "select"),
        (INSERT_ACL, "insert"),
        (UPDATE_ACL, "update"),
        (REFERENCES_ACL, "references"),
    ];
    let has = all.iter().filter(|(acl, _)| rights & acl != 0).map(|(_, name)| *name);
    has.collect::<Vec<_>>().join(",")
}

fn create_options(cx: &mut EvalContext, args: Args) -> Val<Vec<u8>> {
    let Some(p) = properties(cx, args[0])? else {
        return Ok(Some(Vec::new()));
    };
    let mut out: Vec<String> = Vec::new();
    let number = |out: &mut Vec<String>, key: &str, name: &str| {
        let value = p.get::<u64>(key).filter(|&v| v as u32 != 0);
        out.extend(value.map(|v| format!("{name}={}", v as u32)));
    };
    number(&mut out, "max_rows", "max_rows");
    number(&mut out, "min_rows", "min_rows");
    number(&mut out, "avg_row_length", "avg_row_length");
    if let Some(row_type) = p.get::<u64>("row_type").and_then(EnumRowFormat::from_number) {
        let name = ha_row_type(dd_get_old_row_format(row_type));
        out.push(format!("row_format={name}"));
    }
    number(&mut out, "stats_sample_pages", "stats_sample_pages");
    match p.get::<u32>("stats_auto_recalc") {
        Some(1) => out.push("stats_auto_recalc=1".into()),
        Some(2) => out.push("stats_auto_recalc=0".into()),
        _ => {}
    }
    number(&mut out, "key_block_size", "KEY_BLOCK_SIZE");
    if let Some(compress) = p.get_str("compress").filter(|c| !c.is_empty()) {
        out.push(format!("COMPRESSION=\"{}\"", &compress[..compress.len().min(7)]));
    }
    let encrypt_type = p.get_str("encrypt_type").unwrap_or("N");
    let is_schema_encrypted = cx.val_int(args[2])?.unwrap_or(0) != 0;
    let is_encrypted = !encrypt_type.is_empty() && !encrypt_type.eq_ignore_ascii_case("n");
    if is_encrypted || is_schema_encrypted {
        out.push(format!("ENCRYPTION='{encrypt_type}'"));
    }
    let mut flag = |key: &str| {
        let value = p.get_bool(key);
        out.extend(value.map(|on| format!("{key}={}", u8::from(on))));
    };
    flag("stats_persistent");
    flag("pack_keys");
    if p.get_bool("checksum") == Some(true) {
        out.push("checksum=1".into());
    }
    if p.get_bool("delay_key_write") == Some(true) {
        out.push("delay_key_write=1".into());
    }
    if cx.val_int(args[1])?.unwrap_or(0) != 0 {
        out.push("partitioned".into());
    }
    if let Some(engine) = p.get_str("secondary_engine") {
        out.push(format!("SECONDARY_ENGINE=\"{engine}\""));
    }
    Ok(Some(out.join(" ").into_bytes()))
}

fn schema_options(cx: &mut EvalContext, args: Args) -> Val<Vec<u8>> {
    let is_read_only = properties(cx, args[0])?.is_some_and(|p| p.get_bool("read_only") == Some(true));
    let text: &[u8] = if is_read_only { b"READ ONLY=1" } else { b"" };
    Ok(Some(text.to_vec()))
}

fn comment_or_error(cx: &mut EvalContext, args: Args) -> Val<Vec<u8>> {
    let (db, name, table_type) = (text(cx, args[0])?, text(cx, args[1])?, text(cx, args[2])?);
    let options = properties(cx, args[3])?;
    let comment = text(cx, args[4])?;
    let (Some(db), Some(name), Some(table_type), Some(comment)) = (db, name, table_type, comment) else {
        return Ok(None);
    };
    if let Some(options) = options.filter(|_| table_type == "VIEW") {
        let is_valid = options.get_bool("view_valid").unwrap_or(true);
        if is_valid || cx.thd.slot::<TableStatistics>().sql_command == Sqlcom::ShowTables {
            return Ok(Some(b"VIEW".to_vec()));
        }
        return Ok(Some(push_view_warning_or_error(cx, &db, &name)));
    }
    let query_id = cx.thd.query_id;
    let slot = cx.thd.slot::<TableStatistics>();
    let is_this = slot.query_id == query_id && slot.key.as_ref().is_some_and(|k| k.0 == db && k.1 == name);
    if is_this && !slot.error.is_empty() {
        return Ok(Some(slot.error.clone()));
    }
    Ok(Some(comment.into_bytes()))
}

fn private_data(cx: &mut EvalContext, args: Args) -> Val<Vec<u8>> {
    let p = properties(cx, args[0])?.unwrap_or_default();
    let key = text(cx, args[1])?.unwrap_or_default();
    Ok(Some(p.get_str(&key).unwrap_or_default().as_bytes().to_vec()))
}

fn property_key_value(cx: &mut EvalContext, args: Args) -> Val<Vec<u8>> {
    let (Some(p), Some(key)) = (properties(cx, args[0])?, text(cx, args[1])?) else {
        return Ok(None);
    };
    Ok(p.get_str(&key).map(|value| value.as_bytes().to_vec()))
}

fn remove_property_key(cx: &mut EvalContext, args: Args) -> Val<Vec<u8>> {
    let (Some(mut p), Some(key)) = (properties(cx, args[0])?, text(cx, args[1])?) else {
        return Ok(None);
    };
    p.remove(&key);
    Ok(Some(p.raw_string().into_bytes()))
}

fn partition_nodegroup(cx: &mut EvalContext, args: Args) -> Val<Vec<u8>> {
    let p = properties(cx, args[0])?.unwrap_or_default();
    let group = p.get_str("nodegroup_id").unwrap_or("default");
    Ok(Some(group.as_bytes().to_vec()))
}

/// `get_authid_from_quoted_string`: the names without their quotes.
fn authid(quoted: &str) -> (String, String) {
    let (mut user, mut host) = (String::new(), String::new());
    let (mut quote, mut is_host) = (None, false);
    for c in quoted.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            None if matches!(c, '`' | '\'' | '"') => quote = Some(c),
            None if c == '@' => is_host = true,
            _ if is_host => host.push(c),
            _ => user.push(c),
        }
    }
    if host.is_empty() {
        host.push('%');
    }
    (user, host)
}

fn username(cx: &mut EvalContext, args: Args) -> Val<Vec<u8>> {
    match args.first() {
        Some(&arg) => Ok(text(cx, arg)?.map(|name| authid(&name).0.into_bytes())),
        None => Ok(Some(cx.thd.main_security_ctx().priv_user.clone())),
    }
}

fn hostname(cx: &mut EvalContext, args: Args) -> Val<Vec<u8>> {
    match args.first() {
        Some(&arg) => Ok(text(cx, arg)?.map(|name| authid(&name).1.into_bytes())),
        None => Ok(Some(cx.thd.main_security_ctx().priv_host.clone())),
    }
}

fn column_extra(cx: &mut EvalContext, args: Args) -> Val<Vec<u8>> {
    let update_option = text(cx, args[3])?;
    let options = properties(cx, args[5])?;
    let mut numbers = [0; 5];
    for (n, &arg) in numbers
        .iter_mut()
        .zip([args[0], args[1], args[2], args[4], args[6]].iter())
    {
        match cx.val_int(arg)? {
            Some(v) => *n = v,
            None => return Ok(None),
        }
    }
    let [
        is_not_generated,
        is_virtual,
        is_auto_increment,
        is_default_option,
        hidden,
    ] = numbers;
    let mut out: Vec<String> = Vec::new();
    if is_not_generated != 0 {
        if is_default_option != 0 {
            out.push("DEFAULT_GENERATED".into());
        }
        out.extend(update_option.map(|option| format!("on update {option}")));
        if is_auto_increment != 0 {
            out.push("auto_increment".into());
        }
    } else {
        out.push(
            if is_virtual != 0 {
                "VIRTUAL GENERATED"
            } else {
                "STORED GENERATED"
            }
            .into(),
        );
    }
    let has = |key: &str| options.as_ref().is_some_and(|p| p.exists(key));
    if has("masking_policy") {
        out.push("MASKING POLICY".into());
    }
    if has("not_secondary") {
        out.push("NOT SECONDARY".into());
    }
    // HT_HIDDEN_USER
    if hidden == 4 && text(cx, args[7])?.is_some_and(|t| t == "BASE TABLE") {
        out.push("INVISIBLE".into());
    }
    Ok(Some(out.join(" ").into_bytes()))
}

fn cpu_id_mask(cx: &mut EvalContext, args: Args) -> Val<Vec<u8>> {
    let Some(mask) = text(cx, args[0])? else {
        return Ok(None);
    };
    let bits: Vec<bool> = mask.bytes().rev().map(|b| b == b'1').collect();
    let mut ranges = Vec::new();
    let mut start = None;
    for (i, on) in bits.iter().copied().chain([false]).enumerate() {
        match (on, start) {
            (true, None) => start = Some(i),
            (false, Some(from)) => {
                let last = i - 1;
                ranges.push(if from == last {
                    from.to_string()
                } else {
                    format!("{from}-{last}")
                });
                start = None;
            }
            _ => {}
        }
    }
    if ranges.is_empty() {
        let cpus = std::thread::available_parallelism().map_or(1, usize::from);
        ranges.push(format!("0-{}", cpus - 1));
    }
    Ok(Some(ranges.join(",").into_bytes()))
}

/// `Events::reconstruct_interval_expression`: the value as the user wrote it, from the smallest unit of the interval.
fn user_interval(cx: &mut EvalContext, args: Args) -> Val<Vec<u8>> {
    let (Some(value), Some(field)) = (uint(cx, args[0])?, uint(cx, args[1])?) else {
        return Ok(None);
    };
    use dd::EnumIntervalField as F;
    // The units below the first one, each with what separates it.
    let units: &[(u64, char)] = match F::from_number(field) {
        Some(F::YearMonth) => &[(12, '-')],
        Some(F::DayHour) => &[(24, ' ')],
        Some(F::HourMinute | F::MinuteSecond) => &[(60, ':')],
        Some(F::DayMinute) => &[(24, ' '), (60, ':')],
        Some(F::HourSecond) => &[(60, ':'), (60, ':')],
        Some(F::DaySecond) => &[(24, ' '), (60, ':'), (60, ':')],
        _ => &[],
    };
    if units.is_empty() {
        let value = if F::from_number(field) == Some(F::Week) {
            value / 7
        } else {
            value
        };
        return Ok(Some(value.to_string().into_bytes()));
    }
    let (mut rest, mut parts) = (value, Vec::new());
    for &(size, separator) in units.iter().rev() {
        parts.push(format!("{separator}{:02}", rest % size));
        rest /= size;
    }
    parts.push(rest.to_string());
    let text: String = parts.into_iter().rev().collect();
    Ok(Some(format!("'{text}'").into_bytes()))
}

const fn int(name: &'static str, nullable: bool, f: fn(&mut EvalContext, Args) -> Val<i64>) -> Function {
    Function {
        name,
        nullable,
        compute: Compute::Int(f),
    }
}

const fn string(
    name: &'static str,
    nullable: bool,
    length: u32,
    f: fn(&mut EvalContext, Args) -> Val<Vec<u8>>,
) -> Function {
    Function {
        name,
        nullable,
        compute: Compute::Text(length, f),
    }
}

const fn time(name: &'static str, f: fn(&mut EvalContext, Args) -> Val<u64>) -> Function {
    Function {
        name,
        nullable: true,
        compute: Compute::Time(f),
    }
}

/// `MAX_BLOB_WIDTH` in characters
const LONG: u32 = 16_777_216 / 3;

/// Those of tablespaces that only NDB fills are NULL.
static FUNCTIONS: &[Function] = &[
    int("can_access_column", true, can_access_column),
    int("can_access_database", true, can_access_database),
    int("can_access_event", true, can_access_event),
    int("can_access_resource_group", true, can_access_resource_group),
    int("can_access_routine", true, can_access_routine),
    int("can_access_table", true, can_access_table),
    int("can_access_trigger", true, can_access_trigger),
    int("can_access_user", true, can_access_user),
    int("can_access_view", true, can_access_view),
    string("convert_cpu_id_mask", false, 1024, cpu_id_mask),
    string("convert_interval_to_user_interval", true, 256, user_interval),
    string("get_dd_column_privileges", true, 154, column_privileges),
    string("get_dd_create_options", false, 256, create_options),
    string("get_dd_index_private_data", false, 256, private_data),
    int("get_dd_index_sub_part_length", true, index_sub_part_length),
    string("get_dd_property_key_value", true, LONG, property_key_value),
    string("get_dd_schema_options", false, 256, schema_options),
    string("get_dd_tablespace_private_data", false, 256, private_data),
    string("get_jdv_property_key_value", true, LONG, null_text),
    int("internal_auto_increment", true, auto_increment),
    int("internal_avg_row_length", true, avg_row_length),
    time("internal_check_time", check_time),
    int("internal_checksum", true, null),
    int("internal_data_free", true, data_free),
    int("internal_data_length", true, data_length),
    int("internal_dd_char_length", true, dd_char_length),
    string("internal_get_comment_or_error", true, 2048, comment_or_error),
    string("internal_get_dd_column_extra", false, 256, column_extra),
    string("internal_get_enabled_role_json", true, LONG, enabled_roles_json),
    string("internal_get_hostname", true, 256, hostname),
    string("internal_get_mandatory_roles_json", true, LONG, mandatory_roles_json),
    string("internal_get_partition_nodegroup", true, 256, partition_nodegroup),
    string("internal_get_username", true, 97, username),
    int("internal_get_view_warning_or_error", true, get_view_warning_or_error),
    int("internal_index_column_cardinality", true, index_column_cardinality),
    int("internal_index_length", true, index_length),
    int("internal_is_enabled_role", true, is_enabled_role),
    int("internal_is_mandatory_role", true, is_mandatory_role),
    int("internal_keys_disabled", false, keys_disabled),
    int("internal_max_data_length", true, max_data_length),
    int("internal_table_rows", true, table_rows),
    int("internal_tablespace_autoextend_size", true, tablespace_autoextend_size),
    int("internal_tablespace_data_free", true, tablespace_data_free),
    int("internal_tablespace_extent_size", true, tablespace_extent_size),
    string("internal_tablespace_extra", true, 256, null_text),
    int("internal_tablespace_free_extents", true, tablespace_free_extents),
    int("internal_tablespace_id", true, tablespace_id),
    int("internal_tablespace_initial_size", true, tablespace_initial_size),
    string("internal_tablespace_logfile_group_name", true, 256, null_text),
    int("internal_tablespace_logfile_group_number", true, null),
    int("internal_tablespace_maximum_size", true, tablespace_maximum_size),
    string("internal_tablespace_row_format", true, 256, null_text),
    string("internal_tablespace_status", true, 256, tablespace_status),
    int("internal_tablespace_total_extents", true, tablespace_total_extents),
    string("internal_tablespace_type", true, 256, tablespace_type),
    int("internal_tablespace_version", true, null),
    time("internal_update_time", update_time),
    int("internal_use_terminology_previous", false, use_terminology_previous),
    string("roles_graphml", true, LONG, roles_graphml),
    int("is_visible_dd_object", true, is_visible_dd_object),
    string("remove_dd_property_key", true, LONG, remove_property_key),
];
