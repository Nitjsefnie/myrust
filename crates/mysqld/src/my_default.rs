// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, mysys/my_default.cc.

//! The option files. What the groups of the server say in them goes before the words of the command line, so that the
//! command line wins. For every variable it is kept where its value came from.

use crate::my_getopt::Word;
use crate::my_path::*;
use error_log::{ERROR_LEVEL, LogLevel, Logged, WARNING_LEVEL};
use errors::*;
use session::sys_vars::SysVar;
use session::system_variables::VariableSource;
use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

pub const MYSQL_CONFIG_NAME: &str = "my";
/// `load_default_groups`
pub const LOAD_DEFAULT_GROUPS: [&str; 4] = ["mysql_cluster", "mysqld", "server", "mysqld-9.7"];
/// `DEFAULT_SYSCONFDIR`
const DEFAULT_SYSCONFDIR: &str = "/usr/local/mysql/etc/";
const MAX_RECURSION_LEVEL: u32 = 10;

/// `local_message_hook`: the messages go to the error log once there is one, and to the standard error before.
static TO_ERROR_LOG: AtomicBool = AtomicBool::new(false);

pub fn send_messages_to_error_log() {
    TO_ERROR_LOG.store(true, Relaxed);
}

/// `my_message_local`
fn my_message_local(level: LogLevel, code: u32, args: &[Arg]) {
    if TO_ERROR_LOG.load(Relaxed) {
        return error_log::log_message(level, code, "Server", args);
    }
    let text = format(text(code), args);
    let program = std::env::args().next().unwrap_or_default();
    let program = &program[dirname_length(&program)..];
    eprintln!("{program}: [{}] {}", level.label(), String::from_utf8_lossy(&text));
}

/// Where a variable got its value: `variables_hash` and `default_paths`.
#[derive(Default)]
struct Sources {
    variables: HashMap<String, (String, VariableSource)>,
    paths: HashMap<String, VariableSource>,
}

static SOURCES: Mutex<Option<Sources>> = Mutex::new(None);

fn with_sources<T>(f: impl FnOnce(&mut Sources) -> T) -> T {
    f(SOURCES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_default())
}

/// `init_variable_default_paths`
fn init_variable_default_paths(defaults: &Defaults) {
    with_sources(|s| {
        if let Ok(home) = std::env::var("MYSQL_HOME")
            && !home.is_empty()
        {
            s.paths
                .insert(convert_dirname(&home) + "my.cnf", VariableSource::Server);
        }
        let user = unpack_filename("~/");
        for path in ["/etc/my.cnf", "/etc/mysql/my.cnf"] {
            s.paths.insert(path.into(), VariableSource::Global);
        }
        s.paths
            .insert(format!("{DEFAULT_SYSCONFDIR}my.cnf"), VariableSource::Global);
        s.paths.insert(format!("{user}.my.cnf"), VariableSource::User);
        for (path, source) in [
            (&defaults.extra_file, VariableSource::Extra),
            (&defaults.file, VariableSource::Explicit),
        ] {
            if let Some(path) = path {
                s.paths.insert(path.clone(), source);
            }
        }
        s.paths.insert(String::new(), VariableSource::CommandLine);
    });
}

/// The file of the persisted variables is the source of the words that come from it.
pub fn set_persist_path(path: &str) {
    with_sources(|s| s.paths.insert(path.into(), VariableSource::Persisted));
}

/// `update_variable_source`: `word` came from the file `path`, or from the command line when it is empty.
pub fn update_variable_source(word: &[u8], path: &str) {
    let Some(name) = word.strip_prefix(b"--") else { return };
    let name = name.split(|&c| c == b'=').next().unwrap_or(name);
    let mut name = String::from_utf8_lossy(name).replace('-', "_");
    for prefix in ["loose_", "disable_", "enable_", "maximum_", "skip_"] {
        const SKIP: [&str; 6] = [
            "skip_name_resolve",
            "skip_networking",
            "skip_show_database",
            "skip_external_locking",
            "skip_slave_start",
            "skip_replica_start",
        ];
        if !(prefix == "skip_" && SKIP.contains(&name.as_str()))
            && let Some(rest) = name.strip_prefix(prefix)
        {
            name = rest.into();
        }
    }
    with_sources(|s| {
        if let Some(&source) = s.paths.get(path) {
            s.variables.insert(name, (path.into(), source));
        }
    });
}

/// `set_variable_source`
pub fn set_variable_source(var: &'static SysVar) {
    if var.is_option_only() {
        return;
    }
    let Some((path, source)) = with_sources(|s| s.variables.get(var.name).cloned()) else {
        return;
    };
    // The options that are no variables have no state.
    if session::system_variables::find_definition(var.name).is_some_and(|v| std::ptr::eq(v, var)) {
        var.change_state(|state| {
            state.source = source;
            state.path = path;
        });
    }
}

/// `get_defaults_options`: the options about option files, which have to come first.
#[derive(Debug, Default)]
pub struct Defaults {
    pub no_defaults: bool,
    pub file: Option<String>,
    pub extra_file: Option<String>,
    pub group_suffix: Option<String>,
    login_path: Option<String>,
    no_login_paths: bool,
}

fn get_defaults_options(words: &[Vec<u8>], no_defaults: bool) -> (Defaults, usize) {
    let mut d = Defaults {
        no_defaults,
        ..Defaults::default()
    };
    let mut used = 0;
    let mut found_no_defaults = false;
    for word in words {
        let word = String::from_utf8_lossy(word);
        let value = |prefix: &str| word.strip_prefix(prefix).map(str::to_string);
        if word.starts_with("--no-defaults") && used == 0 && !found_no_defaults {
            found_no_defaults = true;
        } else if let (Some(v), None, false) = (value("--defaults-file="), &d.file, no_defaults) {
            d.file = Some(v);
        } else if let (Some(v), None, false) = (value("--defaults-extra-file="), &d.extra_file, no_defaults) {
            d.extra_file = Some(v);
        } else if let (Some(v), None) = (value("--defaults-group-suffix="), &d.group_suffix) {
            d.group_suffix = Some(v);
        } else if word.starts_with("--no-login-paths") && d.login_path.is_none() {
            d.no_login_paths = true;
        } else if let (Some(v), None, false) = (value("--login-path="), &d.login_path, d.no_login_paths) {
            d.login_path = Some(v);
        } else {
            break;
        }
        used += 1;
    }
    (d, used)
}

/// `init_default_directories`; the empty one stands for `--defaults-extra-file`.
fn init_default_directories() -> Vec<String> {
    let mut dirs: Vec<String> = vec!["/etc/".into(), "/etc/mysql/".into(), DEFAULT_SYSCONFDIR.into()];
    if let Ok(home) = std::env::var("MYSQL_HOME") {
        dirs.push(convert_dirname(&cleanup_dirname(&home)));
    }
    dirs.push(String::new());
    dirs.push("~/".into());
    let mut seen = Vec::new();
    // `array_append_string_unique` keeps the last of two equal ones.
    for dir in dirs.into_iter().rev() {
        if !seen.contains(&dir) {
            seen.push(dir);
        }
    }
    seen.reverse();
    seen
}

/// The name of the option file in a directory; in the home directory it begins with a dot.
fn default_file(dir: &str) -> String {
    let dot = if dir == "~/" { "." } else { "" };
    format!("{dir}{dot}{MYSQL_CONFIG_NAME}.cnf")
}

/// The words of the groups `groups` in the files, in their order. The error has been told.
struct Reader<'a> {
    groups: &'a [String],
    words: Vec<Vec<u8>>,
}

enum FileError {
    /// It cannot be read, or everybody may write to it.
    NotRead,
    Fatal,
}

impl Reader<'_> {
    /// `search_default_file_with_ext`
    fn read_file(&mut self, name: &str, level: u32, must_exist: bool) -> Result<(), FileError> {
        let name = &unpack_filename(name);
        let not_there = |code: u32, e: &std::io::Error| {
            if must_exist {
                let text = error_log::my_strerror(e);
                my_message_local(
                    ERROR_LEVEL,
                    code,
                    &[name.into(), e.raw_os_error().unwrap_or(0).into(), (&text).into()],
                );
            }
            Err(FileError::NotRead)
        };
        let meta = match fs::metadata(name) {
            Ok(meta) => meta,
            Err(e) => return not_there(EE_STAT, &e),
        };
        if meta.mode() & 0o002 != 0 && meta.is_file() {
            my_message_local(WARNING_LEVEL, EE_IGNORE_WORLD_WRITABLE_CONFIG_FILE, &[name.into()]);
            return Ok(());
        }
        let text = match fs::read(name) {
            Ok(text) => text,
            Err(e) if meta.is_dir() => return if must_exist { not_there(EE_READ, &e) } else { Ok(()) },
            Err(e) => return not_there(EE_FILENOTFOUND, &e),
        };
        let mut group: Option<String> = None;
        for (number, line) in text.split(|&c| c == b'\n').enumerate() {
            let number = number as u32 + 1;
            let line = line.trim_ascii();
            match line.first() {
                None | Some(b'#' | b';') => {}
                Some(b'!') => self.directive(line[1..].trim_ascii_start(), name, number, level)?,
                Some(b'[') => {
                    let Some(end) = line.iter().position(|&c| c == b']') else {
                        let args = [name.into(), number.into()];
                        my_message_local(ERROR_LEVEL, EE_INCORRECT_GRP_DEFINITION_IN_CONFIG_FILE, &args);
                        return Err(FileError::Fatal);
                    };
                    group = Some(String::from_utf8_lossy(line[1..end].trim_ascii_end()).into_owned());
                }
                Some(_) => {
                    let Some(group) = &group else {
                        my_message_local(
                            ERROR_LEVEL,
                            EE_OPTION_WITHOUT_GRP_IN_CONFIG_FILE,
                            &[name.into(), number.into()],
                        );
                        return Err(FileError::Fatal);
                    };
                    if self.groups.iter().any(|g| g.eq_ignore_ascii_case(group)) {
                        let word = option_of_line(line);
                        update_variable_source(&word, name);
                        self.words.push(word);
                    }
                }
            }
        }
        Ok(())
    }

    /// `!include FILE`, `!includedir DIRECTORY`; another word is ignored.
    fn directive(&mut self, line: &[u8], name: &str, number: u32, level: u32) -> Result<(), FileError> {
        let text = String::from_utf8_lossy(line).into_owned();
        let place = |what: &str, code: u32| {
            my_message_local(ERROR_LEVEL, code, &[what.into(), name.into(), number.into()]);
            Err(FileError::Fatal)
        };
        if level >= MAX_RECURSION_LEVEL {
            let shown = format!("!{text}");
            let args = [(&shown).into(), name.into(), number.into()];
            my_message_local(WARNING_LEVEL, EE_SKIPPING_DIRECTIVE_DUE_TO_MAX_INCLUDE_RECURSION, &args);
            return Ok(());
        }
        let keyword = ["includedir", "include"];
        let found = keyword.iter().find_map(|k| Some((*k, text.strip_prefix(k)?)));
        let Some((keyword, rest)) =
            found.filter(|(_, r)| r.starts_with(|c: char| c.is_ascii_whitespace()) || r.is_empty())
        else {
            return Ok(());
        };
        let argument = String::from_utf8_lossy(remove_end_comment(rest.trim().as_bytes()))
            .trim_end()
            .to_string();
        if argument.is_empty() {
            return place(keyword, EE_WRONG_DIRECTIVE_IN_CONFIG_FILE);
        }
        let mut files = vec![argument.clone()];
        if keyword == "includedir" {
            let names = fs::read_dir(unpack_filename(&argument)).map(|dir| {
                let names = dir.flatten().map(|f| f.file_name().to_string_lossy().into_owned());
                names
                    .filter(|n| n.ends_with(".cnf") && fn_ext(n) + 4 == n.len())
                    .collect::<Vec<_>>()
            });
            match names {
                Ok(mut names) => {
                    names.sort();
                    files = names.iter().map(|n| convert_dirname(&argument) + n).collect();
                }
                Err(e) => {
                    let text = error_log::my_strerror(&e);
                    let args = [(&argument).into(), e.raw_os_error().unwrap_or(0).into(), (&text).into()];
                    my_message_local(ERROR_LEVEL, EE_DIR, &args);
                    return place(keyword, EE_FAILED_PROCESSING_DIRECTIVE);
                }
            }
        }
        for file in files {
            let file = unpack_filename(&file);
            with_sources(|s| {
                if let Some(&source) = s.paths.get(name) {
                    s.paths.insert(file.clone(), source);
                }
            });
            // An included file that fails is told of, and the others go on.
            if self.read_file(&file, level + 1, true).is_err() {
                let _ = place(keyword, EE_FAILED_PROCESSING_DIRECTIVE);
            }
        }
        Ok(())
    }
}

/// `remove_end_comment`: up to a `#` that is in no quotes.
fn remove_end_comment(line: &[u8]) -> &[u8] {
    let (mut quote, mut escape) = (0, false);
    for (i, &c) in line.iter().enumerate() {
        if matches!(c, b'\'' | b'"') && !escape {
            quote = match quote {
                0 => c,
                q if q == c => 0,
                q => q,
            };
        }
        if quote == 0 && c == b'#' {
            return &line[..i];
        }
        escape = quote != 0 && c == b'\\' && !escape;
    }
    line
}

/// `name = value` as the word `--name=value`: without the quotes, and with the characters that `\` stands for.
fn option_of_line(line: &[u8]) -> Vec<u8> {
    let line = remove_end_comment(line).trim_ascii_end();
    let Some(equals) = line.iter().position(|&c| c == b'=') else {
        return [b"--", line].concat();
    };
    let mut value = line[equals + 1..].trim_ascii();
    if let [q @ (b'"' | b'\''), inner @ .., end] = value
        && q == end
    {
        value = inner;
    }
    let mut word = [b"--", line[..equals].trim_ascii_end(), b"="].concat();
    let mut i = 0;
    while i < value.len() {
        if value[i] == b'\\' && i + 1 < value.len() {
            i += 1;
            match value[i] {
                b'n' => word.push(b'\n'),
                b't' => word.push(b'\t'),
                b'r' => word.push(b'\r'),
                b'b' => word.push(8),
                b's' => word.push(b' '),
                c @ (b'"' | b'\'' | b'\\') => word.push(c),
                c => word.extend_from_slice(&[b'\\', c]),
            }
        } else {
            word.push(value[i]);
        }
        i += 1;
    }
    word
}

/// `my_load_defaults`: the words of the option files, then a separator, then those of the command line. `Ok(None)` when
/// `--print-defaults` has printed them; the error has been told.
pub fn load_defaults(args: &[Vec<u8>]) -> Result<Option<(Vec<Word>, Defaults)>, Logged> {
    let program = args.first().cloned().unwrap_or_default();
    let rest = args.get(1..).unwrap_or_default();
    let no_defaults = rest.first().is_some_and(|w| w == b"--no-defaults");
    let (mut defaults, used) = get_defaults_options(rest, no_defaults);
    if defaults.group_suffix.is_none() {
        defaults.group_suffix = std::env::var("MYSQL_GROUP_SUFFIX").ok();
    }
    // fn_expand
    let expand = |f: &mut Option<String>| {
        if let Some(f) = f {
            let here = std::env::current_dir().map(|d| d.to_string_lossy().into_owned());
            *f = fn_format(f, &here.unwrap_or_default(), "");
        }
    };
    expand(&mut defaults.file);
    expand(&mut defaults.extra_file);
    init_variable_default_paths(&defaults);

    let mut groups: Vec<String> = LOAD_DEFAULT_GROUPS.map(String::from).to_vec();
    if let Some(suffix) = &defaults.group_suffix {
        groups.extend(LOAD_DEFAULT_GROUPS.map(|g| format!("{g}{suffix}")));
    }
    let mut reader = Reader {
        groups: &groups,
        words: Vec::new(),
    };
    if read_files(&mut reader, &defaults).is_err() {
        my_message_local(ERROR_LEVEL, EE_FAILED_TO_HANDLE_DEFAULTS_FILE, &[]);
        return Err(Logged);
    }
    let mut own = &rest[used..];
    let print = own.first().is_some_and(|w| w == b"--print-defaults");
    if print {
        own = &own[1..];
    }
    if print && !no_defaults {
        let mut line = format!(
            "{} would have been started with the following arguments:\n",
            String::from_utf8_lossy(&program)
        );
        for word in reader.words.iter().chain(own) {
            let hidden = word.starts_with(b"--password");
            line += &if hidden {
                "--password=*****".into()
            } else {
                String::from_utf8_lossy(word)
            };
            line.push(' ');
        }
        println!("{line}");
        return Ok(None);
    }
    let mut words = vec![Word::Text(program)];
    words.extend(reader.words.into_iter().map(Word::Text));
    words.push(Word::ArgsSeparator);
    for word in own {
        update_variable_source(word, "");
        words.push(Word::Text(word.clone()));
    }
    Ok(Some((words, defaults)))
}

/// `my_search_option_files`
fn read_files(reader: &mut Reader<'_>, defaults: &Defaults) -> Result<(), FileError> {
    let named = |reader: &mut Reader<'_>, file: &str| {
        reader.read_file(file, 0, false).inspect_err(|e| {
            if matches!(e, FileError::NotRead) {
                my_message_local(ERROR_LEVEL, EE_FAILED_TO_OPEN_DEFAULTS_FILE, &[file.into()]);
            }
        })
    };
    if let Some(file) = &defaults.file {
        return named(reader, file);
    }
    if defaults.no_defaults {
        return Ok(());
    }
    for dir in init_default_directories() {
        if dir.is_empty() {
            if let Some(file) = &defaults.extra_file {
                named(reader, file)?;
            }
        } else if let Err(FileError::Fatal) = reader.read_file(&default_file(&dir), 0, false) {
            return Err(FileError::Fatal);
        }
    }
    Ok(())
}

/// `print_defaults`: the part of the help about option files.
pub fn print_defaults(defaults: &Defaults) -> String {
    let mut out = String::from("\nDefault options are read from the following files in the given order:\n");
    for dir in init_default_directories() {
        match &defaults.extra_file {
            _ if !dir.is_empty() => out += &format!("{} ", default_file(&dir)),
            Some(file) => out += &format!("{file} "),
            None => {}
        }
    }
    out += "\nThe following groups are read:";
    for group in LOAD_DEFAULT_GROUPS {
        out += &format!(" {group}");
    }
    if let Some(suffix) = &defaults.group_suffix {
        for group in LOAD_DEFAULT_GROUPS {
            out += &format!(" {group}{suffix}");
        }
    }
    out += "\nThe following options may be given as the first argument:
--print-defaults        Print the program argument list and exit.
--no-defaults           Don't read default options from any option file,
                        except for login file.
--defaults-file=#       Only read default options from the given file #.
--defaults-extra-file=# Read this file after the global files are read.
--defaults-group-suffix=#
                        Also read groups with concat(group, suffix)
--login-path=#          Read this path from the login file.
--no-login-paths        Don't read login paths from the login path file.
";
    out
}

/// `my_load_defaults` for a file of the server's own (`auto.cnf`): the words of one group.
pub fn read_option_file(file: &str, group: &str) -> Result<Vec<Vec<u8>>, Logged> {
    let mut reader = Reader {
        groups: &[group.to_string()],
        words: Vec::new(),
    };
    match reader.read_file(file, 0, false) {
        Err(FileError::Fatal) => {
            my_message_local(ERROR_LEVEL, EE_FAILED_TO_HANDLE_DEFAULTS_FILE, &[]);
            Err(Logged)
        }
        _ => Ok(reader.words),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_of_an_option_file() {
        // As `mysqld --print-defaults` of MySQL prints them.
        for (line, word) in [
            ("max_connections = 77 # so many", "--max_connections=77"),
            ("skip-networking", "--skip-networking"),
            (r#"init_connect="set @a='#'" # quoted"#, "--init_connect=set @a='#'"),
            (r"a = x\ty\sz\q", "--a=x\ty z\\q"),
            ("a=", "--a="),
        ] {
            assert_eq!(
                String::from_utf8(option_of_line(line.as_bytes())).unwrap(),
                word,
                "{line}"
            );
        }
        let words: Vec<Vec<u8>> = [
            "--defaults-file=a",
            "--defaults-group-suffix=.1",
            "--port=1",
            "--defaults-file=b",
        ]
        .map(|w| w.into())
        .to_vec();
        let (defaults, used) = get_defaults_options(&words, false);
        assert_eq!(
            (defaults.file.as_deref(), defaults.group_suffix.as_deref(), used),
            (Some("a"), Some(".1"), 2)
        );
    }
}
