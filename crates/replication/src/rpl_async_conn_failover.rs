// Copyright (c) 2020, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/rpl_async_conn_failover_add_source_udf.cc, ..._delete_source_udf.cc, ..._add_managed_udf.cc,
// ..._delete_managed_udf.cc, ..._reset_udf.cc.

//! The functions `asynchronous_connection_failover_...`, which name the sources that a replica may turn to when its own is gone.

use crate::rpl_msr::{self, Running};
use errors::*;
use handler::ItemResult;
use item::item_udf_func::{UdfArg, UdfCall, UdfFunc, register_udf};
use session::auth_acls::SUPER_ACL;
use session::{Reported, Severity, Thd};
use sql::rpl_async_conn_failover_table_operations::{self as table_operations, Source};
use strings::my_charset_latin1;

/// Why a call cannot be made
type Checked = Result<(), &'static str>;
type Done = Result<Option<String>, Reported>;

const ADD_SOURCE: &str = "asynchronous_connection_failover_add_source";
const DELETE_SOURCE: &str = "asynchronous_connection_failover_delete_source";
const ADD_MANAGED: &str = "asynchronous_connection_failover_add_managed";
const DELETE_MANAGED: &str = "asynchronous_connection_failover_delete_managed";
const RESET: &str = "asynchronous_connection_failover_reset";

const NOT_ALL: &str = "Wrong arguments: You need to specify all mandatory arguments.";
const NO_CHANNEL: &str = "Wrong arguments: You need to specify channel name.";
const NO_HOST: &str = "Wrong arguments: You need to specify hostname.";
const NO_PORT: &str = "Wrong arguments: You need to specify value for port.";
const NO_NAMESPACE: &str = "Wrong arguments: You need to specify a string value for network_namespace.";
const NO_UUID: &str = "Wrong value: Please specify valid UUID for managed name.";

/// Once, at the start
pub fn init() {
    for (name, init, func) in [
        (
            ADD_SOURCE,
            add_source_init as fn(&mut Thd, &[UdfArg]) -> Checked,
            add_source as fn(&mut Thd, &[UdfArg]) -> Done,
        ),
        (DELETE_SOURCE, delete_source_init, delete_source),
        (ADD_MANAGED, add_managed_init, add_managed),
        (DELETE_MANAGED, delete_managed_init, delete_managed),
        (RESET, reset_init, reset),
    ] {
        register_udf(UdfFunc {
            name,
            init,
            func: UdfCall::Text(func, my_charset_latin1),
            nullable_by_arguments: false,
        });
    }
}

fn check(fits: bool, why: &'static str) -> Checked {
    if fits { Ok(()) } else { Err(why) }
}

fn is_text(arg: &UdfArg) -> bool {
    arg.type_ == ItemResult::String
}

fn is_given(arg: &UdfArg) -> bool {
    is_text(arg) && arg.length > 0
}

fn is_within(arg: &UdfArg, range: std::ops::RangeInclusive<i64>) -> bool {
    arg.int().is_some_and(|value| range.contains(&value))
}

/// What each of the functions asks at the end of its checks
fn check_session(thd: &mut Thd) -> Checked {
    let ctx = &thd.security_ctx;
    if !ctx.check_access(SUPER_ACL) && !ctx.has_global_grant("REPLICATION_SLAVE_ADMIN") {
        let privileges = ["SUPER or REPLICATION_SLAVE_ADMIN".into()];
        thd.my_error(ER_SPECIFIC_ACCESS_DENIED_ERROR, &privileges);
        return Err("");
    }
    let locks = thd.prelocked || sql::is_under_lock_tables(thd);
    check(
        !locks,
        "Can't execute the given operation because you have active locked tables.",
    )
}

fn check_source(args: &[UdfArg]) -> Checked {
    check(is_text(&args[0]), NO_CHANNEL)?;
    check(is_given(&args[1]), NO_HOST)?;
    check(args[2].int().is_some(), NO_PORT)?;
    check(args.get(3).is_none_or(is_text), NO_NAMESPACE)
}

fn source<'a>(channel: &'a UdfArg, host: &'a UdfArg, port: &UdfArg) -> Source<'a> {
    Source {
        channel: channel.text(),
        host: host.text(),
        port: number(port),
    }
}

/// The value as it goes into an `uint`
fn number(arg: &UdfArg) -> u32 {
    arg.int().unwrap_or_default() as u32
}

fn finish(thd: &mut Thd, name: &str, done: Result<(), String>, network_namespace: Option<&UdfArg>) -> Done {
    if let Err(why) = done {
        return Err(thd.my_error(ER_UDF_ERROR, &[name.into(), (&why).into()]));
    }
    if network_namespace.is_some_and(|arg| arg.length > 0) {
        thd.push_warning(Severity::Warning, ER_WARN_ASYNC_CONN_FAILOVER_NETWORK_NAMESPACE, &[]);
    }
    Ok(Some(format!("The UDF {name}() executed successfully.")))
}

fn add_source_init(thd: &mut Thd, args: &[UdfArg]) -> Checked {
    check(args.len() >= 3, NOT_ALL)?;
    check(args.len() <= 5, "Wrong arguments: You must specify max 5 arguments.")?;
    check_source(args)?;
    check(
        args.get(4).is_none_or(|weight| is_within(weight, 1..=100)),
        "Wrong arguments: The weight argument value should be integer value between 1-100.",
    )?;
    check_session(thd)
}

fn add_source(thd: &mut Thd, args: &[UdfArg]) -> Done {
    let weight = args.get(4).map_or(50, number);
    let done = table_operations::add_source(source(&args[0], &args[1], &args[2]), weight, b"");
    finish(thd, ADD_SOURCE, done, args.get(3))
}

fn delete_source_init(thd: &mut Thd, args: &[UdfArg]) -> Checked {
    check(args.len() >= 3, NOT_ALL)?;
    check(args.len() <= 4, "Wrong arguments: You must specify max 4 arguments.")?;
    check_source(args)?;
    check_session(thd)
}

fn delete_source(thd: &mut Thd, args: &[UdfArg]) -> Done {
    let done = table_operations::delete_source(source(&args[0], &args[1], &args[2]));
    finish(thd, DELETE_SOURCE, done, args.get(3))
}

fn add_managed_init(thd: &mut Thd, args: &[UdfArg]) -> Checked {
    let [
        channel,
        managed_type,
        managed_name,
        host,
        port,
        namespace,
        primary,
        secondary,
    ] = args
    else {
        return Err(NOT_ALL);
    };
    check(is_text(channel), NO_CHANNEL)?;
    check(
        is_given(managed_type),
        "Wrong arguments: You need to specify managed type.",
    )?;
    check(
        managed_type.text() == b"GroupReplication",
        "Wrong value: Managed type must be GroupReplication.",
    )?;
    check(
        is_given(managed_name),
        "Wrong arguments: You need to specify managed name.",
    )?;
    check(session::uuid::is_valid(managed_name.text()), NO_UUID)?;
    check(is_given(host), NO_HOST)?;
    check(
        is_within(port, 1..=65535),
        "Wrong arguments: The port argument should be integer between 1-65535.",
    )?;
    check(is_text(namespace), NO_NAMESPACE)?;
    check(
        is_within(primary, 1..=100),
        "Wrong arguments: The primary_weight argument should be integer between 1-100.",
    )?;
    check(
        is_within(secondary, 1..=100),
        "Wrong arguments: The secondary_weight argument should be integer between 1-100.",
    )?;
    check_session(thd)
}

fn add_managed(thd: &mut Thd, args: &[UdfArg]) -> Done {
    let source = source(&args[0], &args[3], &args[4]);
    let weights = [number(&args[6]), number(&args[7])];
    let done = table_operations::add_managed(source, args[1].text(), args[2].text(), weights);
    finish(thd, ADD_MANAGED, done, args.get(5))
}

fn delete_managed_init(thd: &mut Thd, args: &[UdfArg]) -> Checked {
    check(args.len() >= 2, NOT_ALL)?;
    check(args.len() <= 2, "Wrong arguments: You must specify all arguments.")?;
    check(is_text(&args[0]), NO_CHANNEL)?;
    check(is_given(&args[1]), "Wrong arguments: You need to specify managed_name.")?;
    check(session::uuid::is_valid(args[1].text()), NO_UUID)?;
    check_session(thd)
}

fn delete_managed(thd: &mut Thd, args: &[UdfArg]) -> Done {
    let done = table_operations::delete_managed(args[0].text(), args[1].text());
    finish(thd, DELETE_MANAGED, done, None)
}

fn reset_init(thd: &mut Thd, args: &[UdfArg]) -> Checked {
    check(args.is_empty(), "Wrong arguments: The function takes no arguments.")?;
    check_session(thd).map_err(|why| match why {
        "" => {
            "Access denied; you need (at least one of) the SUPER or REPLICATION_SLAVE_ADMIN privilege for this operation"
        }
        why => why,
    })?;
    // `is_any_slave_channel_running_with_failover_enabled`
    let runs = rpl_msr::all().into_iter().any(|channel| {
        let has_failover = channel.is_configured() && channel.mi.lock().source_connection_auto_failover;
        has_failover && (channel.io.running() != Running::No || channel.sql.running() != Running::No)
    });
    check(
        !runs,
        "Can't execute the given operation while Replication channels configured with SOURCE_CONNECTION_AUTO_FAILOVER are running.",
    )
}

fn reset(thd: &mut Thd, _: &[UdfArg]) -> Done {
    let done = table_operations::reset();
    let why = |_| format!("The UDF {RESET}() was unable to reset the configuration.");
    finish(thd, RESET, done.map_err(why), None)
}
