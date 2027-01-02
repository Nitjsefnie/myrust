// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/mysqld.cc (handle_early_options, get_options, mysqld_get_one_option, usage).

//! Which options there are, what a few of them do beside setting their variable, and `--help`.

use crate::Exit;
use crate::my_default::{Defaults, print_defaults};
use crate::my_getopt::*;
use crate::my_path::dirname_length;
use error_log::{ERROR_LEVEL, Logged, WARNING_LEVEL, log_err};
use errors::*;
use session::mysqld_options::{MYSQLD_OPTIONS, OPT};
use session::query_options::*;
use session::sql_plugin::PLUGINS;
use session::sys_vars::{SysVar, Value};
use session::sys_vars_hooks::{CORE_FILE, DEFAULT_TLS12_CIPHERS, DEFAULT_TLS13_CIPHERS, expand_sql_mode_silently};
use session::sys_vars_hooks::{text_of, validate_ciphers, validate_tls_version};
use session::system_variables::*;
use session::{Str, SysStr};
use std::collections::BTreeMap;
use std::io::Write;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

/// The options that may be given several times, or have no variable, by name: `--replicate-do-db`, `--plugin-load-add`,
/// `--performance-schema-instrument`. The crates that they are for read them.
static COLLECTED: Mutex<BTreeMap<&'static str, Vec<Vec<u8>>>> = Mutex::new(BTreeMap::new());

pub fn collected(name: &str) -> Vec<Vec<u8>> {
    let all = COLLECTED.lock().unwrap_or_else(|e| e.into_inner());
    all.get(name).cloned().unwrap_or_default()
}

/// Which options were given at all: `thread_cache_size_specified` and the like.
static SPECIFIED: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());

pub fn is_specified(name: &str) -> bool {
    SPECIFIED.lock().unwrap_or_else(|e| e.into_inner()).contains(&name)
}

/// `opt_noacl`, `opt_bin_log`: options that others switch, too.
pub static OPT_BIN_LOG: AtomicBool = AtomicBool::new(true);

pub fn is_help_or_validate_option() -> bool {
    OPT.help.get() || OPT.validate_config.get()
}

pub fn opt_initialize() -> bool {
    OPT.initialize.get() || OPT.initialize_insecure.get()
}

fn options_of(vars: impl Iterator<Item = &'static SysVar>, early: bool) -> Vec<MyOption> {
    vars.filter(|v| v.props.cmd.is_some() && v.is_parse_early() == early)
        .map(MyOption::of_var)
        .collect()
}

fn server_variables() -> impl Iterator<Item = &'static SysVar> {
    all_definitions().iter().filter(|v| v.props.plugin.is_empty())
}

fn plugin_variables() -> impl Iterator<Item = &'static SysVar> {
    all_definitions().iter().filter(|v| !v.props.plugin.is_empty())
}

fn early_options() -> Vec<MyOption> {
    options_of(server_variables().chain(MYSQLD_OPTIONS), true)
}

fn normal_options() -> Vec<MyOption> {
    options_of(server_variables().chain(MYSQLD_OPTIONS), false)
}

/// The options of the plugins, `--NAME` and `--plugin-NAME` for each.
fn plugin_options() -> Vec<MyOption> {
    let make = || {
        let mut options = options_of(plugin_variables(), false);
        options.extend(PLUGINS.iter().filter(|p| p.optional).map(MyOption::of_plugin));
        options
    };
    let mut options = make();
    options.extend(make().into_iter().map(|o| MyOption {
        name: format!("plugin-{}", o.name),
        is_plugin_name: true,
        ..o
    }));
    options
}

/// `handle_early_options`: those that decide how the others are read, or where the messages go.
pub fn handle_early_options(words: &mut Vec<Word>) -> Result<(), ExitCode> {
    handle_options(words, &early_options(), Unknown::Skip, &mut mysqld_get_one_option)?;
    if OPT.initialize_insecure.get() {
        OPT.initialize.set(true);
    }
    Ok(())
}

/// The options that say where the files are, and no others.
pub fn handle_directory_options(words: &[Word]) -> Result<(), ExitCode> {
    let is_wanted = |v: &&SysVar| ["basedir", "datadir", "plugin_dir"].contains(&v.name);
    let options = options_of(server_variables().filter(is_wanted), false);
    handle_options(&mut words.to_vec(), &options, Unknown::Skip, &mut |_, _| Ok(()))
}

/// What the variables of a component read that is there before the options are: every other option is unknown to them.
pub fn handle_component_options(words: &[Word], owner: &'static str) -> Result<(), ExitCode> {
    let options = options_of(variables_of(owner), false);
    handle_options(&mut words.to_vec(), &options, Unknown::IsError, &mut |_, _| Ok(()))
}

/// `my_error` where there is no session: what the client would be told goes to the log.
pub fn log_my_error(code: u32, args: &[Arg]) {
    let message = format(text(code), args);
    log_err!(ERROR_LEVEL, ER_SERVER_NO_SESSION_TO_SEND_TO, code, &message);
}

pub fn set_text(cell: &session::sys_vars::CellStr, text: &str) {
    cell.set(Some(text.as_bytes().into()));
}

fn deprecated(old: &str, new: &str) {
    log_err!(WARNING_LEVEL, ER_DEPRECATE_MSG_WITH_REPLACEMENT, old, new);
}

fn deprecated_no_replacement(old: &str) {
    log_err!(WARNING_LEVEL, ER_DEPRECATE_MSG_NO_REPLACEMENT, old);
}

/// `mysqld_get_one_option`: after the option has its value.
fn mysqld_get_one_option(option: &MyOption, argument: Argument<'_>) -> Result<(), Logged> {
    let Target::Var(var) = option.target else { return Ok(()) };
    if option.is_plugin_name {
        deprecated(&option.name, &option.name["plugin-".len()..]);
    }
    if let Some(new) = var.alias_of {
        deprecated(var.name, new);
    }
    SPECIFIED.lock().unwrap_or_else(|e| e.into_inner()).push(var.name);
    let text = argument.text().unwrap_or(b"");
    let shown = String::from_utf8_lossy(text).into_owned();
    if var.name.starts_with("admin_ssl_") || var.name.starts_with("admin_tls_") {
        session::sys_vars_hooks::ADMIN_TLS_CONFIGURED.store(true, Relaxed);
    }
    // `parse_filter_arg`: a filter may begin with the channel it is for.
    let rule = shown.split_once(':').map_or(&shown[..], |(_, rule)| rule);
    match var.name {
        "ansi" => {
            let mut vars = global_system_variables_mut();
            vars.sql_mode = session::MODE_ANSI;
            vars.transaction_isolation = 3;
        }
        "character_set_server" if !is_specified("collation_server") => OPT.collation_server.set(None),
        "transaction_isolation" => {
            global_system_variables_mut().transaction_isolation = OPT.transaction_isolation.get()
        }
        "transaction_read_only" => {
            global_system_variables_mut().transaction_read_only = OPT.transaction_read_only.get()
        }
        "ssl_cipher" | "admin_ssl_cipher" if !validate_ciphers(var.name, &shown, DEFAULT_TLS12_CIPHERS) => {
            return Err(Logged);
        }
        "tls_ciphersuites" | "admin_tls_ciphersuites" if !validate_ciphers(var.name, &shown, DEFAULT_TLS13_CIPHERS) => {
            return Err(Logged);
        }
        "tls_version" | "admin_tls_version" if !validate_tls_version(text) => {
            log_err!(ERROR_LEVEL, ER_INVALID_TLS_VERSION, &shown);
            return Err(Logged);
        }
        "user" => match text_of(OPT.user.get()) {
            now if now.is_empty() => set_text(&OPT.user, &shown),
            now if now == shown => {}
            now => log_err!(WARNING_LEVEL, ER_THE_USER_ABIDES, &shown, &now),
        },
        "symbolic_links" => {
            let what = match OPT.symbolic_links.get() {
                false => {
                    "Disabling symbolic links using --skip-symbolic-links (or equivalent) is the default. Consider not \
                     using this option as it"
                }
                true => "Enabling symbolic using --symbolic-links/-s (or equivalent)",
            };
            deprecated_no_replacement(what);
        }
        "show_slave_auth_info" => {
            deprecated("show-slave-auth-info", "show-replica-auth-info");
            OPT.show_replica_auth_info.set(OPT.show_slave_auth_info.get());
        }
        "binlog_format" => deprecated_no_replacement("binlog_format"),
        "binlog_max_flush_queue_time" => deprecated_no_replacement("--binlog_max_flush_queue_time"),
        "sync_relay_log_info" => deprecated_no_replacement("--sync-relay-log-info"),
        "character_set_client_handshake" => deprecated_no_replacement("--character-set-client-handshake"),
        "innodb_native_foreign_keys" => deprecated_no_replacement("--innodb_native_foreign_keys"),
        "enable_cascade_triggers" => deprecated_no_replacement("--enable_cascade_triggers"),
        "early_plugin_load" => deprecated_no_replacement("--early-plugin-load"),
        "master_retry_count" => {
            deprecated(
                "--master-retry-count",
                "'CHANGE REPLICATION SOURCE TO SOURCE_RETRY_COUNT = <num>'",
            );
        }
        "version" => {
            print_out(&(server_version_line(&program_name(), GLOBAL.version.get()) + "\n"));
            std::process::exit(0);
        }
        "version_with_update" => {
            print_out(&(server_version_line(&program_name(), GLOBAL.version_with_update.get()) + "\n"));
            std::process::exit(0);
        }
        "log_bin" => {
            let off = argument == Argument::Disabled;
            OPT_BIN_LOG.store(!off, Relaxed);
            if off {
                OPT.log_bin.set(None);
            } else if argument == Argument::None {
                // Without a name: one named after the host.
                set_text(&OPT.log_bin, "");
            }
        }
        "core_file" => CORE_FILE.set(true),
        "skip_new" => {
            GLOBAL.delay_key_write.set(0);
            GLOBAL.concurrent_insert.set(0);
            GLOBAL.automatic_sp_privileges.set(false);
            OPT.symbolic_links.set(false);
        }
        // Without a file name: one named after the host.
        "log_error" | "log_diagnostic" if argument == Argument::None => var.store_global(&Value::Str(Str::Static(""))),
        // `--skip-log-error` is as if it was not there.
        "log_error" | "log_diagnostic" if argument == Argument::Disabled => var.store_global(&Value::Null),
        "replicate_do_table" | "replicate_ignore_table" | "replicate_wild_do_table" | "replicate_wild_ignore_table"
            if !rule.contains('.') =>
        {
            let code = match var.name {
                "replicate_do_table" => ER_RPL_CANT_ADD_DO_TABLE,
                "replicate_ignore_table" => ER_RPL_CANT_ADD_IGNORE_TABLE,
                "replicate_wild_do_table" => ER_RPL_FILTER_ADD_WILD_DO_TABLE_FAILED,
                _ => ER_RPL_FILTER_ADD_WILD_IGNORE_TABLE_FAILED,
            };
            // MySQL has cut the channel off by then, and shows what was before it.
            log_err!(ERROR_LEVEL, code, shown.split(':').next().unwrap_or_default());
            return Err(Logged);
        }
        "replicate_rewrite_db" => {
            let code = match rule.split_once("->") {
                None => ER_RPL_REWRITEDB_MISSING_ARROW,
                Some((from, _)) if from.trim().is_empty() => ER_RPL_REWRITEDB_EMPTY_FROM,
                Some((_, to)) if to.trim().is_empty() => ER_RPL_REWRITEDB_EMPTY_TO,
                Some(_) => 0,
            };
            if code != 0 {
                log_err!(ERROR_LEVEL, code);
                return Err(Logged);
            }
        }
        "plugin_load" => {
            COLLECTED
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove("plugin_load");
        }
        _ => {}
    }
    if var.has_no_place() || var.name.starts_with("performance_schema_") {
        // One list, which `--plugin-load` empties first.
        let name = if var.name == "plugin_load_add" {
            "plugin_load"
        } else {
            var.name
        };
        let mut all = COLLECTED.lock().unwrap_or_else(|e| e.into_inner());
        let all = all.entry(name).or_default();
        all.push(text.to_vec());
        if name.ends_with("_db") || name.ends_with("_table") {
            var.store_global(&Value::Str(all.join(&0).as_slice().into()));
        }
    }
    Ok(())
}

/// `my_progname`: the first word of the command line.
pub fn program_name() -> String {
    PROGNAME.lock().unwrap_or_else(|e| e.into_inner()).clone()
}
pub static PROGNAME: Mutex<String> = Mutex::new(String::new());

/// `print_explicit_version`
fn server_version_line(program: &str, version: SysStr) -> String {
    format!(
        "{program}  Ver {} for {} on {} ({})",
        text_of(version),
        text_of(GLOBAL.version_compile_os.get()),
        text_of(GLOBAL.version_compile_machine.get()),
        text_of(GLOBAL.version_comment.get())
    )
}

/// `get_options`: the options of the server, those of the plugins, and what follows from them.
pub fn get_options(words: &mut Vec<Word>) -> Result<(), Exit> {
    let mut options = normal_options();
    if is_help_or_validate_option() || opt_initialize() {
        let verbosity = if opt_initialize() { 2 } else { 1 };
        GLOBAL.log_error_verbosity.set(verbosity);
        if let Some(option) = options.iter_mut().find(|o| o.name == "log-error-verbosity") {
            option.default = Value::Uint(verbosity);
        }
    }
    handle_options(words, &options, Unknown::Skip, &mut mysqld_get_one_option).map_err(|_| Exit::ABORT)?;

    error_log::set_verbosity(GLOBAL.log_error_verbosity.get());
    let list = text_of(GLOBAL.log_error_suppression_list.get());
    if let Err(at) = error_log::parse_suppression_list(&list, true) {
        let args = ["log_error_suppression_list".into(), list[at..].into()];
        let code = ER_CANT_SET_ERROR_SUPPRESSION_LIST_FROM_COMMAND_LINE;
        error_log::log_message(ERROR_LEVEL, code, "Server", &args);
        set_text(&GLOBAL.log_error_suppression_list, "");
    }
    if !OPT.help.get() && OPT.verbose.get() {
        log_err!(ERROR_LEVEL, ER_VERBOSE_REQUIRES_HELP);
    }
    let slow = GLOBAL.log_slow_admin_statements.get()
        || GLOBAL.log_queries_not_using_indexes.get()
        || GLOBAL.log_slow_replica_statements.get();
    if slow && !GLOBAL.slow_query_log.get() {
        log_err!(WARNING_LEVEL, ER_POINTLESS_WITHOUT_SLOWLOG);
    }
    let mut vars = global_system_variables_mut();
    if vars.net_buffer_length > vars.max_allowed_packet {
        let (buffer, packet) = (vars.net_buffer_length, vars.max_allowed_packet);
        log_err!(WARNING_LEVEL, ER_WASTEFUL_NET_BUFFER_SIZE, buffer, packet);
    }
    if !is_help_or_validate_option() && !vars.explicit_defaults_for_timestamp {
        log_err!(WARNING_LEVEL, ER_DEPRECATED_TIMESTAMP_IMPLICIT_DEFAULTS);
    }
    if OPT.skip_grant_tables.get() && !is_help_or_validate_option() {
        GLOBAL.skip_networking.set(true);
    }
    if GLOBAL.skip_networking.get() {
        GLOBAL.port.set(0);
    }
    if GLOBAL.flush.get() {
        GLOBAL.flush_time.set(0);
    }
    let put = |bits: u64, bit: u64, on: bool| if on { bits | bit } else { bits & !bit };
    let mut bits = put(
        vars.option_bits,
        OPTION_BIG_SELECTS,
        vars.max_join_size == session::sys_vars::HA_POS_ERROR,
    );
    if opt_initialize() && !OPT.autocommit.get() {
        OPT.autocommit.set(true);
        log_err!(
            WARNING_LEVEL,
            ER_WARN_OPTION_RESET_AND_IGNORED_DURING_INITIALIZE,
            "--autocommit"
        );
    }
    bits = put(bits, OPTION_AUTOCOMMIT, OPT.autocommit.get());
    bits = put(bits, OPTION_NOT_AUTOCOMMIT, !OPT.autocommit.get());
    vars.option_bits = bits;
    vars.sql_mode = expand_sql_mode_silently(vars.sql_mode);
    vars.sysdate_is_now = OPT.sysdate_is_now.get();
    vars.long_query_time_us = (vars.long_query_time * 1e6) as u64;
    drop(vars);
    if is_specified("autocommit")
        && let Some(var) = find_definition("autocommit")
    {
        crate::my_default::set_variable_source(var);
    }
    GLOBAL.have_symlink.set(if OPT.symbolic_links.get() { 0 } else { 2 });
    if GLOBAL.super_read_only.get() {
        GLOBAL.read_only.set(true);
    }
    if opt_initialize() {
        OPT_BIN_LOG.store(false, Relaxed);
    }
    GLOBAL.log_bin.set(OPT_BIN_LOG.load(Relaxed));
    if !GLOBAL.log_bin.get() && !is_specified("log_replica_updates") && !is_specified("log_slave_updates") {
        GLOBAL.log_replica_updates.set(false);
    }
    // The plugins read theirs when they start; nothing between here and there looks at them.
    handle_options(words, &plugin_options(), Unknown::Skip, &mut mysqld_get_one_option).map_err(|_| Exit::ABORT)?;
    for plugin in PLUGINS.iter().filter(|p| p.name.starts_with("ndb")) {
        plugin.set_load_option(session::sql_plugin::LoadOption::Off);
    }
    Ok(())
}

/// The words that nobody knew: an error for each kind.
pub fn check_remaining(words: &mut Vec<Word>) -> Result<(), Logged> {
    handle_options(words, &[], Unknown::IsError, &mut mysqld_get_one_option).map_err(|_| Logged)?;
    if let Some(Word::Text(extra)) = words.get(1) {
        log_err!(ERROR_LEVEL, ER_EXCESS_ARGUMENTS, extra);
        log_err!(error_log::INFORMATION_LEVEL, ER_VERBOSE_HINT);
        return Err(Logged);
    }
    Ok(())
}

/// `usage`
pub fn usage(defaults: &Defaults) {
    let program = program_name();
    let program = &program[dirname_length(&program)..];
    let mut out = server_version_line(program, GLOBAL.version.get());
    out += &format!("\nBuildID[sha1]={}\n", text_of(GLOBAL.build_id.get()));
    out += "Copyright (c) 2000, 2026, Oracle and/or its affiliates.

Oracle is a registered trademark of Oracle Corporation and/or its
affiliates. Other names may be trademarks of their respective
owners.

Starts the MySQL database server.

";
    out += &format!("Usage: {program} [OPTIONS]\n");
    if !OPT.verbose.get() {
        out += "\nFor more help options (several pages), use mysqld --verbose --help.\n";
    } else {
        out += &print_defaults(defaults);
        out.push('\n');
        let mut options = early_options();
        options.append(&mut normal_options());
        options.extend(plugin_options().into_iter().filter(|o| !o.is_plugin_name));
        if let Some(option) = options.iter_mut().find(|o| o.name == "log-error-verbosity") {
            option.default = Value::Uint(1);
        }
        options.sort_by(|a, b| a.name.cmp(&b.name));
        out += &my_print_help(&options);
        out += &my_print_variables(&options);
        out += "\nTo see what values a running MySQL server is using, type
'mysqladmin variables' instead of 'mysqld --verbose --help'.\n";
    }
    print_out(&out);
}

/// `print!` ends the program when its reader has enough, as `| head -1` does.
fn print_out(text: &str) {
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(text.as_bytes()).and_then(|()| out.flush());
}
