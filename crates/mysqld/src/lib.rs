// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/mysqld.cc.

//! The program: options, connections, authentication, commands. What a statement does comes from outside, as a
//! `protocol::Dispatcher`; the accounts are in crate `auth`.

pub mod auth;
mod auto_options;
mod bootstrap;
pub mod connection;
pub mod crypt_genhash;
mod fix_paths;
pub mod hooks;
mod manifest;
pub mod my_default;
pub mod my_getopt;
mod my_path;
pub mod options;
mod performance_schema;
mod sha2_password;
pub mod socket_connection;
mod sql_bootstrap;
pub mod sql_initialize;
pub mod sql_parse;
mod sys;

use error_log::{ERROR_LEVEL, INFORMATION_LEVEL, Logged, SYSTEM_LEVEL, WARNING_LEVEL, log_err};
use errors::*;
use fix_paths::*;
pub use hooks::ServerHooks;
use my_getopt::Word;
use options::*;
use session::mysqld_options::OPT;
use session::persisted_variable as persisted;
use session::sql_plugin::PLUGINS;
use session::sys_vars::SysVar;
use session::sys_vars_hooks::{CORE_FILE, text_of};
use session::system_variables::{find_definition, global_system_variables_mut};
use session::{GLOBAL, Thd, Value};
use std::fs::File;
use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

/// What the crates above bring.
pub struct Server {
    pub dispatcher: Box<dyn protocol::Dispatcher>,
    pub hooks: Box<dyn ServerHooks>,
}

/// The server ends with this code, and everything about the reason has been told.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Exit(pub i32);

impl Exit {
    pub const SUCCESS: Exit = Exit(0);
    /// `MYSQLD_ABORT_EXIT`
    pub const ABORT: Exit = Exit(1);
    /// `mysqld_main` returns before there is anything for `unireg_abort` to end.
    pub const AT_ONCE: Exit = Exit(-1);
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
    let server = Arc::new(server);
    let started = start_and_serve(&mut words, &defaults, &home, &server);
    let Exit(code) = match started {
        Ok(()) => Exit::SUCCESS,
        Err(Exit::AT_ONCE) => {
            error_log::flush_error_log_messages();
            return Exit::ABORT.0;
        }
        Err(exit) => {
            // unireg_abort
            if opt_initialize() && exit != Exit::SUCCESS && !OPT.validate_config.get() {
                sql_initialize::log_data_directory_unusable(&datadir());
            }
            error_log::flush_error_log_messages();
            if IS_LAUNCHER.load(Relaxed) {
                return exit.0;
            }
            if OPT.help.get() {
                usage(&defaults);
            } else if exit != Exit::SUCCESS {
                log_err!(ERROR_LEVEL, ER_ABORTING);
            }
            // `--init-file` may have ended the server, and well.
            signal_parent(exit == Exit::SUCCESS);
            exit
        }
    };
    clean_up(&server, started.is_ok() || exit_is_told(Exit(code)));
    delete_pid_file();
    log_final_messages();
    error_log::flush_error_log_messages();
    code
}

/// `clean_up` tells its steps, unless `--initialize` went well.
fn exit_is_told(exit: Exit) -> bool {
    !is_help_or_validate_option() && (exit != Exit::SUCCESS || !opt_initialize())
}

/// The plugins, the engines among them, have been started.
static PLUGINS_INITIALIZED: AtomicBool = AtomicBool::new(false);

/// `clean_up`, `plugin_shutdown`
fn clean_up(server: &Server, print_message: bool) {
    if print_message {
        log_err!(INFORMATION_LEVEL, ER_BINLOG_END);
    }
    if PLUGINS_INITIALIZED.swap(false, Relaxed) {
        let tell = !opt_initialize();
        sql::query_logger::cleanup();
        server.hooks.clean_up();
        if tell {
            log_err!(INFORMATION_LEVEL, ER_PLUGINS_SHUTDOWN_START);
        }
        for plugin in PLUGINS.iter().rev().filter(|p| p.is_active()) {
            if tell {
                log_err!(INFORMATION_LEVEL, ER_PLUGIN_SHUTTING_DOWN_PLUGIN, plugin.name);
            }
            server.hooks.plugin_deinitialize(plugin.name);
        }
        if tell {
            log_err!(INFORMATION_LEVEL, ER_PLUGINS_SHUTDOWN_END);
        }
    }
    if print_message {
        log_err!(INFORMATION_LEVEL, ER_COMPONENTS_INFRASTRUCTURE_SHUTDOWN_START);
        log_err!(INFORMATION_LEVEL, ER_COMPONENTS_INFRASTRUCTURE_SHUTDOWN_END, 0);
    }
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
    server: &Arc<Server>,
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
    if GLOBAL.ssl_fips_mode.get() != 0 && !is_help_or_validate_option() {
        log_err!(ERROR_LEVEL, ER_SSL_FIPS_MODE_ERROR, "there is no FIPS provider");
        return Err(Exit::ABORT);
    }
    if !OPT.validate_config.get() {
        adjust_related_options();
    }
    sys::set_umask();
    manifest::load_components(words)?;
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
    if OPT.chroot.get().is_some() {
        log_err!(ERROR_LEVEL, ER_NOT_SUPPORTED_YET, "--chroot");
        return Err(Exit::ABORT);
    }
    if OPT.daemonize.get() {
        daemonize()?;
    }
    become_user()?;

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
    let abort = |Logged| Exit::ABORT;
    auto_options::init_server_auto_options(&data).map_err(|Logged| {
        log_err!(ERROR_LEVEL, ER_CANT_CREATE_UUID);
        Exit::ABORT
    })?;
    for plugin in PLUGINS.iter().filter(|p| !p.is_active()) {
        log_err!(INFORMATION_LEVEL, ER_PLUGIN_DISABLED, plugin.name);
    }
    PLUGINS_INITIALIZED.store(true, Relaxed);
    ::auth::dynamic_privilege_init();
    sha2_password::init();
    connection::register_status_readers();
    performance_schema::configure();
    server.hooks.init_server_components(opt_initialize()).map_err(abort)?;
    sql::query_logger::init(&program_name(), opt_initialize());
    if !is_specified("server_id") {
        log_err!(INFORMATION_LEVEL, ER_WARN_NO_SERVERID_SPECIFIED);
    }
    if opt_initialize() {
        check_remaining(words).map_err(abort)?;
        tls::init(true).map_err(abort)?;
        server.hooks.init_grant_tables(true).map_err(abort)?;
        set_persisted();
        bootstrap::process_bootstrap(server).map_err(abort)?;
        return Err(Exit::SUCCESS);
    }
    let listener = socket_connection::MysqldSocketListener::setup().map_err(abort)?;
    if GLOBAL.report_port.get() == 0 {
        GLOBAL.report_port.set(GLOBAL.port.get());
    }
    // `ft_init_stopwords`
    if GLOBAL.ft_stopword_file.get().is_none() {
        set_text(&GLOBAL.ft_stopword_file, "(built-in)");
    }
    let pid_file = create_pid_file();
    check_remaining(words).and(pid_file).map_err(abort)?;
    let no_acl = OPT.skip_grant_tables.get();
    tls::init(false).map_err(abort)?;
    server.hooks.init_grant_tables(no_acl).map_err(abort)?;
    set_persisted();
    bootstrap::process_bootstrap(server).map_err(abort)?;
    if connection::MUST_END.load(Relaxed) {
        return Err(Exit::SUCCESS);
    }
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
    if let Some(address) = GLOBAL.admin_address.get().filter(|_| !GLOBAL.skip_networking.get()) {
        let (address, port) = (text_of(Some(address)), GLOBAL.admin_port.get());
        log_err!(
            SYSTEM_LEVEL,
            ER_SERVER_STARTUP_ADMIN_INTERFACE,
            &address,
            port,
            &comment
        );
    }
    signal_parent(true);
    connection::connection_event_loop(listener, server);
    Ok(())
}

/// The process that started this one waits here for how the start went.
static LAUNCHER: Mutex<Option<File>> = Mutex::new(None);
/// This is the process that waits: it has nothing to tell.
static IS_LAUNCHER: AtomicBool = AtomicBool::new(false);

fn signal_parent(good: bool) {
    let launcher = LAUNCHER.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(mut pipe) = launcher {
        if good && std::io::stdout().is_terminal() {
            println!("mysqld is running as pid {}", std::process::id());
        }
        let _ = pipe.write_all(&[good.into()]);
    }
}

/// `--daemonize`: this process goes on as a grandchild of the one that was started, which ends when the server is ready.
fn daemonize() -> Result<(), Exit> {
    if opt_initialize() {
        eprintln!("Initialize and daemon options are incompatible.");
        return Err(Exit::ABORT);
    }
    let terminal = std::io::stdout().is_terminal() || std::io::stderr().is_terminal();
    if GLOBAL.log_error.get().is_none() && terminal {
        set_text(&GLOBAL.log_error, "");
    }
    let failed = |_| {
        log_err!(ERROR_LEVEL, ER_FAILED_START_MYSQLD_DAEMON);
        Exit::ABORT
    };
    std::env::set_current_dir("/").map_err(|e| {
        log_err!(ERROR_LEVEL, ER_CANNOT_CHANGE_TO_ROOT_DIR, &error_log::my_strerror(&e));
        Exit::ABORT
    })?;
    match sys::daemonize().map_err(failed)? {
        sys::Daemonized::Daemon(pipe) => {
            *LAUNCHER.lock().unwrap_or_else(|e| e.into_inner()) = Some(pipe);
            Ok(())
        }
        sys::Daemonized::Launcher(good) => {
            // The daemon has the messages, too.
            error_log::discard_error_log_messages();
            IS_LAUNCHER.store(true, Relaxed);
            if good {
                return Err(Exit::SUCCESS);
            }
            log_err!(ERROR_LEVEL, ER_FAILED_START_MYSQLD_DAEMON);
            Err(Exit::ABORT)
        }
    }
}

/// `check_user`, `set_user`: a server that root starts goes on as the user of `--user`, which root has to name.
fn become_user() -> Result<(), Exit> {
    let user = OPT.user.get().map(|u| String::from_utf8_lossy(&u).into_owned());
    let own = sys::effective_user();
    if own != 0 {
        if user.is_some_and(|u| sys::find_user(&u).is_none_or(|i| i.uid != own)) {
            log_err!(WARNING_LEVEL, ER_USER_REQUIRES_ROOT);
        }
        return Ok(());
    }
    let Some(user) = user else {
        if opt_initialize() {
            return Ok(());
        }
        log_err!(ERROR_LEVEL, ER_REALLY_RUN_AS_ROOT);
        return Err(Exit::ABORT);
    };
    if user == "root" {
        return Ok(());
    }
    let Some(info) = sys::find_user(&user) else {
        log_err!(ERROR_LEVEL, ER_USER_WHAT_USER, &user);
        return Err(Exit::ABORT);
    };
    if opt_initialize()
        && let Err(e) = std::os::unix::fs::chown(datadir(), Some(info.uid), Some(info.gid))
    {
        let _ = e;
        log_err!(ERROR_LEVEL, ER_CANT_CHOWN_DATADIR, &user);
        return Err(Exit::ABORT);
    }
    sys::set_user(&user, info).map_err(|(call, e)| {
        let code = if call == "setgid" {
            ER_FAIL_SETGID
        } else {
            ER_FAIL_SETUID
        };
        log_err!(ERROR_LEVEL, code, &error_log::my_strerror(&e));
        Exit::ABORT
    })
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
    binlog::rpl_filter::set_filters([collected("binlog_do_db"), collected("binlog_ignore_db")]);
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
    if !sql::query_logger::check_options() {
        return Err(Exit::ABORT);
    }
    if !OPT.validate_config.get() && opt_initialize() {
        sql_initialize::initialize_create_data_directory(&datadir()).map_err(|Logged| Exit::ABORT)?;
    }
    if !is_help_or_validate_option() {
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
        // `utf8_alias_lookup`: which of the two it means is a matter of a session.
        let is_alias = name.eq_ignore_ascii_case("utf8");
        if is_alias {
            log_err!(ERROR_LEVEL, ER_INVALID_SERVER_OPTION_CHARSET);
        }
        let found = get_charset_by_csname(name.as_bytes()).filter(|_| !is_alias);
        found.ok_or_else(|| {
            log_err!(ERROR_LEVEL, ER_FAILED_TO_FIND_CHARSET_NAME, &name);
            Exit::ABORT
        })
    };
    let mut default = charset(&OPT.character_set_server)?;
    if OPT.collation_server.get().is_some() {
        let name = text_of(OPT.collation_server.get());
        let is_alias = name.get(..5).is_some_and(|n| n.eq_ignore_ascii_case("utf8_"));
        if is_alias {
            log_err!(ERROR_LEVEL, ER_INVALID_SERVER_OPTION_COLLATION, &name);
        }
        let Some(collation) = get_charset_by_name(name.as_bytes()).filter(|_| !is_alias) else {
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
