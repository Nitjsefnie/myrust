// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/mysqld.cc (fix_paths, check_secure_file_priv_path, create_pid_file, setup_error_log,
// set_ports, calculate_mysql_home_from_my_progname), mysys/my_file.cc (is_file_or_dir_world_writable).

//! Where the files of the server are, and its pid file.

use crate::Exit;
use crate::my_path::*;
use crate::options::*;
use error_log::{ERROR_LEVEL, INFORMATION_LEVEL, Logged, WARNING_LEVEL, log_err, my_strerror};
use errors::*;
use session::GLOBAL;
use session::mysqld_options::OPT;
use session::sys_vars_hooks::text_of;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

/// `MYSQL_DATADIR`, `PLUGINDIR`, `SHAREDIR`, all below `DEFAULT_MYSQL_HOME`.
const MYSQL_DATADIR: &str = "data";
const PLUGINDIR: &str = "lib/plugin";
const SHAREDIR: &str = "share";
/// `MYSQL_PORT`, `MYSQL_UNIX_ADDR`
const MYSQL_PORT: u32 = 3306;
const MYSQL_UNIX_ADDR: &str = "/tmp/mysql.sock";

/// `substitute_progpath`: the whole path of the program.
pub fn substitute_progpath(name: &str) -> String {
    if name.starts_with('/') {
        return name.into();
    }
    let found = if name.contains('/') {
        my_realpath(name).ok()
    } else {
        let path = std::env::var("PATH").unwrap_or_default();
        path.split(':')
            .find_map(|dir| my_realpath(&format!("{dir}/{name}")).ok())
    };
    found.unwrap_or_else(|| {
        log_err!(WARNING_LEVEL, ER_FAILED_TO_GET_ABSOLUTE_PATH, name);
        name.into()
    })
}

/// `calculate_mysql_home_from_my_progname`: the directory above the one of the program.
pub fn mysql_home(program: &str) -> String {
    match std::env::var("MY_BASEDIR_VERSION") {
        Ok(home) => home,
        Err(_) => cleanup_dirname(&format!("{}/../", &program[..dirname_length(program)])),
    }
}

/// The data directory as it is before the options are read.
pub fn default_datadir(home: &str) -> String {
    my_load_path(&convert_dirname(MYSQL_DATADIR), home)
}

pub fn datadir() -> String {
    text_of(GLOBAL.datadir.get())
}

/// `set_ports`
pub fn set_ports() {
    let env = |name: &str| std::env::var(name).ok();
    if GLOBAL.port.get() == 0 && !GLOBAL.skip_networking.get() {
        let port = env("MYSQL_TCP_PORT").map_or(MYSQL_PORT, |p| p.parse().unwrap_or(0));
        GLOBAL.port.set(port);
    }
    if GLOBAL.socket.get().is_none() {
        set_text(
            &GLOBAL.socket,
            &env("MYSQL_UNIX_PORT").unwrap_or(MYSQL_UNIX_ADDR.into()),
        );
    }
}

fn given(cell: &session::sys_vars::CellStr) -> Option<String> {
    Some(text_of(cell.get())).filter(|t| !t.is_empty())
}

/// The directories of the program, the data and the plugins, as the options have them now.
pub fn directories() -> [String; 3] {
    let home = convert_dirname(&text_of(GLOBAL.basedir.get()));
    let home = convert_dirname(&my_realpath(&home).unwrap_or(home));
    let below = |cell, default: &str| my_load_path(&convert_dirname(&given(cell).unwrap_or(default.into())), &home);
    let data = below(&GLOBAL.datadir, MYSQL_DATADIR);
    let plugins = below(&GLOBAL.plugin_dir, PLUGINDIR);
    [home, data, plugins]
}

/// `fix_paths`
pub fn fix_paths(hostname: &str) -> Result<(), Exit> {
    let [home, data, plugins] = directories();
    set_text(&GLOBAL.basedir, &home);
    set_text(&GLOBAL.datadir, &data);
    let pid_file = given(&GLOBAL.pid_file).unwrap_or(format!("{hostname}.pid"));
    set_text(&GLOBAL.pid_file, &my_load_path(&pid_file, &data));
    set_text(&GLOBAL.plugin_dir, &plugins);

    let share = convert_dirname(&format!("{home}{SHAREDIR}"));
    let messages = given(&GLOBAL.lc_messages_dir).unwrap_or_default();
    set_text(
        &GLOBAL.lc_messages_dir,
        &my_load_path(&convert_dirname(&messages), &share),
    );
    let charsets = given(&GLOBAL.character_sets_dir).unwrap_or(format!("{share}charsets/"));
    set_text(
        &GLOBAL.character_sets_dir,
        &convert_dirname(&my_load_path(&charsets, &share)),
    );

    // init_tmpdir: a list with `:` between its parts.
    let tmpdir = given(&GLOBAL.tmpdir).or(std::env::var("TMPDIR").ok().filter(|d| !d.is_empty()));
    let tmpdir = tmpdir.unwrap_or("/tmp".into());
    for dir in tmpdir.split(':').map(cleanup_dirname) {
        if let Err(e) = fs::metadata(&dir) {
            let (errno, text) = (e.raw_os_error().unwrap_or(0), my_strerror(&e));
            eprintln!(
                "{}: Can't get stat of '{dir}' (OS errno {errno} - {text})",
                program_name()
            );
            return Err(Exit::ABORT);
        }
    }
    if given(&GLOBAL.tmpdir).is_none() {
        set_text(&GLOBAL.tmpdir, &tmpdir);
    }
    if given(&GLOBAL.replica_load_tmpdir).is_none() {
        let first = tmpdir.split(':').next().unwrap_or("/tmp");
        set_text(&GLOBAL.replica_load_tmpdir, first);
    }
    if OPT.help.get() {
        return Ok(());
    }

    if opt_initialize() {
        set_text(&GLOBAL.secure_file_priv, "");
    }
    let secure = text_of(GLOBAL.secure_file_priv.get());
    if !secure.is_empty() && !secure.eq_ignore_ascii_case("NULL") {
        match my_realpath(&secure) {
            Ok(path) => set_text(&GLOBAL.secure_file_priv, &convert_dirname(&path)),
            Err(e) => {
                log_err!(
                    ERROR_LEVEL,
                    EE_REALPATH,
                    &secure,
                    e.raw_os_error().unwrap_or(0),
                    &my_strerror(&e)
                );
                log_err!(ERROR_LEVEL, ER_SEC_FILE_PRIV_CANT_ACCESS_DIR, &secure);
                return Err(Exit::ABORT);
            }
        }
    }
    check_secure_file_priv_path()
}

fn check_secure_file_priv_path() -> Result<(), Exit> {
    let secure = text_of(GLOBAL.secure_file_priv.get());
    if secure.is_empty() {
        if opt_initialize() {
            log_err!(INFORMATION_LEVEL, ER_SEC_FILE_PRIV_IGNORED);
        } else {
            log_err!(WARNING_LEVEL, ER_SEC_FILE_PRIV_EMPTY);
        }
        return Ok(());
    }
    if secure.eq_ignore_ascii_case("NULL") {
        log_err!(INFORMATION_LEVEL, ER_SEC_FILE_PRIV_NULL);
        return Ok(());
    }
    // One of the two holds the other.
    let overlap = |dir: &str| {
        let dir = my_realpath(dir).map(|d| convert_dirname(&d)).unwrap_or(dir.into());
        dir.starts_with(&secure) || secure.starts_with(&dir)
    };
    if overlap(&datadir()) {
        log_err!(WARNING_LEVEL, ER_SEC_FILE_PRIV_DIRECTORY_INSECURE, "Data directory");
    } else if fs::exists(text_of(GLOBAL.plugin_dir.get())).unwrap_or(false)
        && overlap(&text_of(GLOBAL.plugin_dir.get()))
    {
        log_err!(WARNING_LEVEL, ER_SEC_FILE_PRIV_DIRECTORY_INSECURE, "Plugin directory");
    }
    match fs::metadata(&secure) {
        Ok(meta) if meta.mode() & 0o007 != 0 => {
            log_err!(WARNING_LEVEL, ER_SEC_FILE_PRIV_DIRECTORY_PERMISSIONS);
            Ok(())
        }
        Ok(_) => Ok(()),
        Err(_) => {
            log_err!(ERROR_LEVEL, ER_SEC_FILE_PRIV_CANT_STAT);
            Err(Exit::ABORT)
        }
    }
}

/// `setup_error_log`: opens the file of the log, if there is to be one, and writes what waited.
pub fn setup_error_log(hostname: &str) -> Result<(), Exit> {
    let to_file = GLOBAL.log_error.get().filter(|_| !is_help_or_validate_option());
    match to_file {
        Some(name) => {
            let name = String::from_utf8_lossy(&name).into_owned();
            let file = match () {
                () if name.is_empty() => format!("{}{hostname}.err", datadir()),
                () if dirname_length(&name) == 0 && fn_ext(&name) == name.len() => format!("./{name}.err"),
                () if dirname_length(&name) == 0 => format!("./{name}"),
                () => fn_format(&name, ".", ".err"),
            };
            set_text(&GLOBAL.log_error, &file);
            error_log::open_error_log(&file).map_err(|e| {
                log_err!(ERROR_LEVEL, ER_CANT_OPEN_ERROR_LOG, &file, ": ", &my_strerror(&e));
                error_log::flush_error_log_messages();
                Exit::ABORT
            })
        }
        None => {
            set_text(&GLOBAL.log_error, "stderr");
            Ok(())
        }
    }
}

/// `setup_error_log_components`: from here on, a line is written at once.
pub fn setup_error_log_components() -> Result<(), Exit> {
    let services = text_of(GLOBAL.log_error_services.get());
    if let Err(e) = error_log::set_services(&services) {
        let default = "log_filter_internal; log_sink_internal";
        set_text(&GLOBAL.log_error_services, default);
        let _ = error_log::set_services(default);
        error_log::flush_error_log_messages();
        let at = match e {
            error_log::LogErrorStackError::Wrong(at) if at < services.len() => at,
            _ => 0,
        };
        log_err!(
            ERROR_LEVEL,
            ER_CANT_START_ERROR_LOG_SERVICE,
            "log_error_services",
            &services[at..]
        );
        return Err(Exit::ABORT);
    }
    if text_of(GLOBAL.log_error.get()) == "stderr" {
        log_err!(INFORMATION_LEVEL, ER_ERROR_LOG_DESTINATION_NOT_A_FILE, "stderr");
    }
    error_log::start_logging();
    Ok(())
}

/// `test_if_case_insensitive`: 1 when the file system does not tell `a` from `A`, -1 when it cannot be found out.
pub fn test_if_case_insensitive(dir: &str) -> i32 {
    let name = |ext: &str| format!("{dir}mysqld_tmp_file_case_insensitive_test.{ext}");
    let (lower, upper) = (name("lower-test"), name("LOWER-TEST"));
    let _ = fs::remove_file(&upper);
    if fs::File::create(&lower).is_err() {
        log_err!(WARNING_LEVEL, ER_CANT_CREATE_TEST_FILE, &lower);
        return -1;
    }
    let insensitive = fs::exists(&upper).unwrap_or(false);
    let _ = fs::remove_file(&lower);
    insensitive.into()
}

static PID_FILE_CREATED: AtomicBool = AtomicBool::new(false);

/// `create_pid_file`: the test runner takes the server for started once it is there.
pub fn create_pid_file() -> Result<(), Logged> {
    let name = text_of(GLOBAL.pid_file.get());
    let mut dir = name.as_str();
    let mut accessible = true;
    while let Some(end) = dir.rfind('/').filter(|&i| i > 0) {
        dir = &dir[..end];
        match fs::metadata(dir) {
            Ok(meta) if meta.mode() & 0o002 != 0 => {
                log_err!(WARNING_LEVEL, ER_PID_FILE_PRIV_DIRECTORY_INSECURE, dir);
                break;
            }
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::PermissionDenied => accessible = false,
            Err(e) => {
                log_err!(ERROR_LEVEL, ER_CANT_CHECK_PID_PATH, &my_strerror(&e));
                return Err(Logged);
            }
        }
    }
    if !accessible {
        log_err!(WARNING_LEVEL, ER_PID_FILEPATH_LOCATIONS_INACCESSIBLE);
    }
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o664)
        .open(&name);
    // In one call: whoever waits for the file reads it as soon as it is there.
    match file.and_then(|mut f| f.write_all(format!("{}\n", std::process::id()).as_bytes())) {
        Ok(()) => {
            PID_FILE_CREATED.store(true, Relaxed);
            Ok(())
        }
        Err(e) => {
            log_err!(ERROR_LEVEL, ER_CANT_CREATE_PID_FILE, &my_strerror(&e));
            Err(Logged)
        }
    }
}

/// `delete_pid_file`, unless another server has written its own since.
pub fn delete_pid_file() {
    if !PID_FILE_CREATED.swap(false, Relaxed) {
        return;
    }
    let name = text_of(GLOBAL.pid_file.get());
    let own = fs::read_to_string(&name).is_ok_and(|t| t.trim() == std::process::id().to_string());
    if own {
        let _ = fs::remove_file(&name);
    }
}

/// `my_find_build_id`: the number that the linker gave this program, from its own ELF notes.
pub fn my_find_build_id() -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut exe = fs::File::open("/proc/self/exe").ok()?;
    let mut read = |at: u64, len: usize| {
        let mut bytes = vec![0; len];
        exe.seek(SeekFrom::Start(at)).ok()?;
        exe.read_exact(&mut bytes).ok()?;
        Some(bytes)
    };
    let number = |b: &[u8]| b.iter().rev().fold(0u64, |n, &b| n << 8 | u64::from(b));
    let head = read(0, 64)?;
    let (table, size, count) = (number(&head[32..40]), number(&head[54..56]), number(&head[56..58]));
    const PT_NOTE: u64 = 4;
    const NT_GNU_BUILD_ID: u64 = 3;
    for i in 0..count {
        let segment = read(table + i * size, 56)?;
        if number(&segment[..4]) != PT_NOTE {
            continue;
        }
        let notes = read(number(&segment[8..16]), number(&segment[32..40]) as usize)?;
        let mut left = notes.as_slice();
        while left.len() >= 12 {
            let (name, desc) = (number(&left[..4]) as usize, number(&left[4..8]) as usize);
            let start = 12 + name.next_multiple_of(4);
            let end = start + desc;
            if number(&left[8..12]) == NT_GNU_BUILD_ID && left.get(12..15) == Some(b"GNU") {
                return Some(left.get(start..end)?.iter().map(|b| format!("{b:02x}")).collect());
            }
            left = left.get(end.next_multiple_of(4)..)?;
        }
    }
    None
}
