// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/mysqld.cc.

//! The program: options, connections, authentication, commands. What a statement does comes from outside, as a
//! `protocol::Dispatcher`; the accounts too, as an [`auth::AclLookup`].

pub mod auth;
pub mod connection;
pub mod crypt_genhash;
mod fix_paths;
pub mod my_default;
pub mod my_getopt;
mod my_path;
pub mod options;
pub mod socket_connection;
pub mod sql_parse;
mod sys;

use error_log::{ERROR_LEVEL, INFORMATION_LEVEL, LogLevel, Logged, SYSTEM_LEVEL, WARNING_LEVEL, log_err};
use errors::*;
use fix_paths::*;
use my_getopt::Word;
use options::*;
use session::mysqld_options::OPT;
use session::persisted_variable as persisted;
use session::sys_vars::SysVar;
use session::sys_vars_hooks::{CORE_FILE, text_of};
use session::system_variables::{find_definition, global_system_variables_mut};
use session::{GLOBAL, Thd, Value};
use std::sync::Arc;

/// What the crates above bring.
pub struct Server {
    pub dispatcher: Box<dyn protocol::Dispatcher>,
    pub accounts: Box<dyn auth::AclLookup>,
}

/// The server ends with this code, and everything about the reason has been told.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Exit(pub i32);

impl Exit {
    pub const SUCCESS: Exit = Exit(0);
    /// `MYSQLD_ABORT_EXIT`
    pub const ABORT: Exit = Exit(1);
}

/// `mysqld_main`. Returns the exit code.
pub fn mysqld_main(args: &[Vec<u8>], server: Server) -> i32 {
    let mut args = args.to_vec();
    let given = args
        .first()
        .map_or(String::new(), |a| String::from_utf8_lossy(a).into_owned());
    let program = substitute_progpath(&given);
    args[0] = program.clone().into_bytes();
    *PROGNAME.lock().unwrap_or_else(|e| e.into_inner()) = program.clone();
    let home = mysql_home(&program);
    set_text(&GLOBAL.basedir, &home);
    let (mut words, defaults) = match my_default::load_defaults(&args) {
        Ok(Some(words)) => words,
        Ok(None) => return Exit::SUCCESS.0,
        Err(Logged) => {
            error_log::flush_error_log_messages();
            return Exit::ABORT.0;
        }
    };
    my_default::send_messages_to_error_log();
    // Empty is an option without a value, and stands for a file named after the host; without the option there is none.
    GLOBAL.log_error.set(None);
    let Exit(code) = match start_and_serve(&mut words, &defaults, &home, server) {
        Ok(()) => Exit::SUCCESS,
        Err(exit) => {
            // unireg_abort
            error_log::flush_error_log_messages();
            if OPT.help.get() {
                usage(&defaults);
            } else if exit != Exit::SUCCESS {
                log_err!(ERROR_LEVEL, ER_ABORTING);
            }
            exit
        }
    };
    delete_pid_file();
    log_final_messages();
    error_log::flush_error_log_messages();
    code
}

fn log_final_messages() {
    if is_help_or_validate_option() {
        return;
    }
    if opt_initialize() {
        log_err!(SYSTEM_LEVEL, ER_SRV_INIT_END);
        return;
    }
    let (version, comment) = (text_of(GLOBAL.version.get()), text_of(GLOBAL.version_comment.get()));
    log_err!(
        SYSTEM_LEVEL,
        ER_SERVER_SHUTDOWN_COMPLETE,
        &program_name(),
        &version,
        &comment
    );
    log_err!(SYSTEM_LEVEL, ER_SRV_END);
}

/// The value that the words give an option that is wanted before all others.
fn peek(words: &[Word], name: &str) -> Option<String> {
    let of = |w: &Word| {
        let Word::Text(w) = w else { return None };
        let w = String::from_utf8_lossy(w).into_owned();
        let (n, v) = w.strip_prefix("--")?.split_once('=')?;
        (n.replace('-', "_") == name).then(|| v.to_string())
    };
    words.iter().rev().find_map(of)
}

/// `Persisted_variables_cache::init`: `mysqld-auto.cnf` of the data directory, unless it is not wanted.
fn load_persisted(words: &mut Vec<Word>, no_defaults: bool, home: &str) -> Result<(), Exit> {
    let dir = peek(words, "datadir").map(|d| my_path::my_load_path(&my_path::convert_dirname(&d), "./"));
    let dir = dir.unwrap_or_else(|| default_datadir(home));
    let dir = my_path::convert_dirname(&my_path::my_realpath(&dir).unwrap_or(dir));
    let file = format!("{dir}mysqld-auto.cnf");
    my_default::set_persist_path(&file);
    let wanted = peek(words, "persisted_globals_load").and_then(|v| my_getopt::get_bool_argument(v.as_bytes()));
    persisted::load_persist_file(&file, !no_defaults && wanted != Some(false)).map_err(|Logged| Exit::ABORT)?;
    append_persisted(words, persisted::parse_early_words(), &file);
    Ok(())
}

fn append_persisted(words: &mut Vec<Word>, more: Vec<Vec<u8>>, file: &str) {
    if more.is_empty() {
        return;
    }
    if !words.contains(&Word::PersistArgsSeparator) {
        words.push(Word::PersistArgsSeparator);
    }
    for word in more {
        my_default::update_variable_source(&word, file);
        words.push(Word::Text(word));
    }
}

fn start_and_serve(
    words: &mut Vec<Word>,
    defaults: &my_default::Defaults,
    home: &str,
    server: Server,
) -> Result<(), Exit> {
    load_persisted(words, defaults.no_defaults, home)?;
    let early = handle_early_options(words);
    error_log::set_local_time(GLOBAL.log_timestamps.get() != 0);
    if !is_help_or_validate_option() {
        let code = if opt_initialize() {
            ER_SRV_INIT_START
        } else {
            ER_SRV_START
        };
        log_err!(SYSTEM_LEVEL, code);
    }
    early.map_err(|_| Exit::ABORT)?;
    if !OPT.validate_config.get() {
        adjust_related_options();
    }
    sys::set_umask();
    let file = format!(
        "{}mysqld-auto.cnf",
        peek(words, "datadir").map_or(String::new(), |d| d + "/")
    );
    append_persisted(words, persisted::read_only_words(), &file);

    let hostname = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or("localhost".into());
    let hostname = hostname.trim();
    set_text(&GLOBAL.hostname, hostname);
    init_common_variables(words, hostname).inspect_err(|_| {
        let _ = setup_error_log(hostname);
    })?;
    if OPT.help.get() || OPT.validate_config.get() {
        set_ports();
        let _ = setup_error_log(hostname);
        if OPT.validate_config.get() {
            check_remaining(words).map_err(|Logged| Exit::ABORT)?;
        }
        return Err(Exit::SUCCESS);
    }
    // What the start cannot do yet must not look as if it had been done.
    let missing = [
        (opt_initialize(), "--initialize"),
        (OPT.daemonize.get(), "--daemonize"),
        (OPT.chroot.get().is_some(), "--chroot"),
        (GLOBAL.init_file.get().is_some(), "--init-file"),
    ];
    if let Some((_, option)) = missing.iter().find(|m| m.0) {
        log_err!(ERROR_LEVEL, ER_NOT_SUPPORTED_YET, *option);
        return Err(Exit::ABORT);
    }

    sys::my_init_signals(OPT.gdb.get());
    if CORE_FILE.get() && !sys::allow_core_files() {
        log_err!(WARNING_LEVEL, ER_CORE_VALUES);
    }
    let data = datadir();
    if let Err(e) = std::env::set_current_dir(&data) {
        let errno = e.raw_os_error().unwrap_or(0);
        log_err!(
            ERROR_LEVEL,
            ER_CANT_SET_DATA_DIR,
            &data,
            errno,
            &error_log::my_strerror(&e)
        );
        return Err(Exit::ABORT);
    }
    set_ports();
    setup_error_log(hostname)?;
    setup_error_log_components()?;
    if !is_specified("server_id") {
        log_err!(INFORMATION_LEVEL, ER_WARN_NO_SERVERID_SPECIFIED);
    }
    let listener = socket_connection::MysqldSocketListener::setup().map_err(|e| {
        // The listener's messages have no numbers here yet.
        for line in e.lines() {
            error_log::log_text(LogLevel::Error, 0, "Server", line.into());
        }
        Exit::ABORT
    })?;
    if GLOBAL.report_port.get() == 0 {
        GLOBAL.report_port.set(GLOBAL.port.get());
    }
    let pid_file = create_pid_file();
    check_remaining(words).and(pid_file).map_err(|Logged| Exit::ABORT)?;
    set_persisted();
    let (version, comment) = (text_of(GLOBAL.version.get()), text_of(GLOBAL.version_comment.get()));
    let (socket, port) = (text_of(GLOBAL.socket.get()), GLOBAL.port.get());
    log_err!(
        SYSTEM_LEVEL,
        ER_SERVER_STARTUP_MSG,
        &program_name(),
        &version,
        &socket,
        port,
        &comment
    );
    connection::connection_event_loop(listener, &Arc::new(server));
    Ok(())
}

/// `set_persisted_options`, in a session of the server's own.
fn set_persisted() {
    let id = session::thd_manager::THD_MANAGER.get_new_thread_id();
    let mut thd = Thd::new(id);
    persisted::set_persisted_options(&mut thd);
    drop(thd);
    error_log::set_thread_id(0);
    session::thd_manager::THD_MANAGER.release_thread_id(id);
}

/// `adjust_related_options`: what the number of open files allows.
fn adjust_related_options() {
    if opt_initialize() {
        OPT.skip_grant_tables.set(true);
    }
    const TABLE_OPEN_CACHE_MIN: u64 = 400;
    let (connections, tables) = (GLOBAL.max_connections.get(), GLOBAL.table_open_cache.get());
    let limit = GLOBAL.open_files_limit.get();
    let wanted = (10 + connections + tables * 2)
        .max(connections * 5)
        .max(if limit != 0 { limit } else { 5000 });
    let effective = sys::set_max_open_files(wanted);
    if effective < wanted {
        let code = if limit == 0 {
            ER_CHANGED_MAX_OPEN_FILES
        } else {
            ER_CANT_INCREASE_MAX_OPEN_FILES
        };
        log_err!(WARNING_LEVEL, code, effective, wanted);
    }
    GLOBAL.open_files_limit.set(effective);
    let requested = effective.min(wanted);
    let most = requested.saturating_sub(10 + TABLE_OPEN_CACHE_MIN * 2);
    if most < connections {
        log_err!(WARNING_LEVEL, ER_CHANGED_MAX_CONNECTIONS, most, connections);
        GLOBAL.max_connections.set(most);
    }
    let most = (requested.saturating_sub(10 + GLOBAL.max_connections.get()) / 2).max(TABLE_OPEN_CACHE_MIN);
    if most < tables {
        log_err!(WARNING_LEVEL, ER_CHANGED_TABLE_OPEN_CACHE, most, tables);
        GLOBAL.table_open_cache.set(most);
    }
    let default = (400 + GLOBAL.table_open_cache.get() / 2).min(2000);
    default_from_others("table_definition_cache", default);
}

/// `update_default`, and the value too when no option gave one.
fn default_from_others(name: &'static str, default: u64) {
    let var: &'static SysVar = find_definition(name).expect("a variable of the server");
    var.change_state(|s| s.default = Some(Value::Uint(default)));
    if !is_specified(name) {
        var.store_global(&Value::Uint(default));
    }
}

/// `init_common_variables`: the options, and what follows from them and the machine.
fn init_common_variables(words: &mut Vec<Word>, hostname: &str) -> Result<(), Exit> {
    set_text(&GLOBAL.build_id, &my_find_build_id().unwrap_or_default());
    get_options(words)?;
    fix_paths(hostname)?;
    let (version, update) = (text_of(GLOBAL.version.get()), text_of(GLOBAL.version_with_update.get()));
    if !is_help_or_validate_option() {
        log_err!(INFORMATION_LEVEL, ER_BUILD_ID, &text_of(GLOBAL.build_id.get()));
        log_err!(INFORMATION_LEVEL, ER_BASEDIR_SET_TO, &text_of(GLOBAL.basedir.get()));
        let code = if opt_initialize() {
            ER_STARTING_INIT
        } else {
            ER_STARTING_AS
        };
        log_err!(SYSTEM_LEVEL, code, &program_name(), &version, std::process::id());
        log_err!(SYSTEM_LEVEL, ER_SERVER_VERSION_INFO, &update);
        if !opt_initialize() {
            log_err!(
                SYSTEM_LEVEL,
                ER_SERVER_STARTING_WITH_RESOURCE,
                sys::num_vcpus(),
                "logical CPUs"
            );
            let memory = sys::physical_memory();
            log_err!(
                SYSTEM_LEVEL,
                ER_SERVER_STARTING_WITH_RESOURCE,
                memory,
                "bytes of physical memory"
            );
        }
    }
    let connections = GLOBAL.max_connections.get();
    default_from_others("thread_cache_size", (8 + connections / 100).min(100));
    let hosts = if connections > 500 {
        (628 + (connections - 500) / 20).min(2000)
    } else {
        128 + connections
    };
    default_from_others("host_cache_size", hosts);
    if GLOBAL.back_log.get() == 0 {
        GLOBAL.back_log.set(connections.min(65535));
    }
    init_character_sets()?;
    for (file, name) in [
        (&GLOBAL.general_log_file, ".log"),
        (&GLOBAL.slow_query_log_file, "-slow.log"),
    ] {
        if file.get().is_none_or(|f| f.is_empty()) {
            set_text(file, &format!("{}{hostname}{name}", datadir()));
        }
    }
    if !is_help_or_validate_option() && !opt_initialize() {
        let insensitive = test_if_case_insensitive(&datadir()) == 1;
        GLOBAL.lower_case_file_system.set(insensitive);
        if insensitive && GLOBAL.lower_case_table_names.get() == 0 {
            if is_specified("lower_case_table_names") {
                log_err!(ERROR_LEVEL, ER_LOWER_CASE_TABLE_NAMES_CS_DD_ON_CI_FS_UNSUPPORTED);
                return Err(Exit::ABORT);
            }
            log_err!(WARNING_LEVEL, ER_LOWER_CASE_TABLE_NAMES_USING_2, &datadir());
            GLOBAL.lower_case_table_names.set(2);
        } else if !insensitive && GLOBAL.lower_case_table_names.get() == 2 {
            log_err!(WARNING_LEVEL, ER_LOWER_CASE_TABLE_NAMES_USING_0, &datadir());
            GLOBAL.lower_case_table_names.set(0);
        }
    }
    Ok(())
}

/// The options that name a character set, a collation or a locale give the variables their values.
fn init_character_sets() -> Result<(), Exit> {
    use session::charset::*;
    let charset = |cell: &session::sys_vars::CellStr| {
        let name = text_of(cell.get());
        get_charset_by_csname(name.as_bytes()).ok_or_else(|| {
            log_err!(ERROR_LEVEL, ER_FAILED_TO_FIND_CHARSET_NAME, &name);
            Exit::ABORT
        })
    };
    let mut default = charset(&OPT.character_set_server)?;
    if OPT.collation_server.get().is_some() {
        let name = text_of(OPT.collation_server.get());
        let Some(collation) = get_charset_by_name(name.as_bytes()) else {
            log_err!(ERROR_LEVEL, ER_FAILED_TO_FIND_COLLATION_NAME, &name);
            return Err(Exit::ABORT);
        };
        if collation.csname != default.csname {
            log_err!(ERROR_LEVEL, ER_INVALID_COLLATION_FOR_CHARSET, &name, default.csname);
            return Err(Exit::ABORT);
        }
        default = collation;
    } else {
        set_text(&OPT.collation_server, default.m_coll_name);
    }
    let filesystem = charset(&OPT.character_set_filesystem)?;
    let locale = |cell: &session::sys_vars::CellStr| {
        let name = text_of(cell.get());
        session::sql_locale::my_locale_by_name(name.as_bytes()).unwrap_or_else(|| {
            log_err!(ERROR_LEVEL, ER_FAILED_TO_FIND_LOCALE_NAME, &name);
            session::sql_locale::my_locale_by_name(b"en_US").expect("the default locale")
        })
    };
    let (messages, times) = (locale(&OPT.lc_messages), locale(&OPT.lc_time_names));
    let own = CollationId(default.number as u16);
    let mut client = own;
    // A client cannot speak a character set whose characters have two bytes at least.
    if default.mbminlen > 1 {
        log_err!(INFORMATION_LEVEL, ER_FIXING_CLIENT_CHARSET, default.csname, "latin1");
        let latin1 = get_charset_by_csname(b"latin1").expect("latin1 is built in");
        client = CollationId(latin1.number as u16);
    }
    let mut vars = global_system_variables_mut();
    vars.collation_server = own;
    vars.collation_database = own;
    vars.collation_connection = client;
    vars.character_set_results = client;
    vars.character_set_client = client;
    vars.character_set_filesystem = CollationId(filesystem.number as u16);
    vars.lc_messages = messages.number.into();
    vars.lc_time_names = times.number.into();
    Ok(())
}
