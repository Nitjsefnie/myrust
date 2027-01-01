// Copyright (c) 2002, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, mysys/my_getopt.cc.

//! The command line and what the option files add to it. Reading goes in turns: each takes out of the words the options it
//! knows (`handle_options`), and leaves the others for the next.

use crate::my_default::set_variable_source;
use error_log::{ERROR_LEVEL, Logged, WARNING_LEVEL, log_err};
use errors::*;
use session::keycaches::{KEY_CACHE_VARIABLES, set_key_cache_parameter};
use session::set_var::{find_set, find_set_from_flags, find_type, limit_double, limit_signed, limit_unsigned};
use session::sql_plugin::{GLOBAL_PLUGIN_TYPELIB_NAMES, LoadOption, Plugin};
use session::sys_vars::{ArgType, Kind, SysVar, Value};
use session::system_variables::find_definition;
use std::borrow::Cow;

/// A word of the command line. The separators say where a word comes from, which cannot be told from its text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Word {
    Text(Vec<u8>),
    /// Behind it are the words of the command line, before it those of the option files.
    ArgsSeparator,
    /// Behind it are the variables of `mysqld-auto.cnf` that have to be set at the start.
    PersistArgsSeparator,
}

/// What an option sets.
#[derive(Clone, Copy)]
pub enum Target {
    Var(&'static SysVar),
    /// Whether the plugin runs.
    Plugin(&'static Plugin),
}

/// `my_option`
pub struct MyOption {
    /// With `-` between its words.
    pub name: String,
    pub comment: Cow<'static, str>,
    pub short: u8,
    pub arg_type: ArgType,
    pub kind: Kind,
    pub default: Value,
    pub target: Target,
    /// `--plugin-NAME`: the other name of a plugin's option.
    pub is_plugin_name: bool,
}

impl MyOption {
    pub fn of_var(var: &'static SysVar) -> MyOption {
        MyOption {
            name: var.name.replace('_', "-"),
            comment: var.comment.clone(),
            short: var.props.short,
            arg_type: var.props.cmd.unwrap_or(ArgType::NoArg),
            kind: var.kind,
            // An option that is no variable has no state in the registry.
            default: match find_definition(var.name) {
                Some(v) if std::ptr::eq(v, var) => var.compiled_default(),
                _ => var.default.clone(),
            },
            target: Target::Var(var),
            is_plugin_name: false,
        }
    }

    pub fn of_plugin(plugin: &'static Plugin) -> MyOption {
        MyOption {
            name: plugin.name.replace('_', "-").to_ascii_lowercase(),
            comment: format!(
                "Enable or disable {} plugin. Possible values are ON, OFF, FORCE (don't start if the plugin fails to load).",
                plugin.name
            )
            .into(),
            short: 0,
            arg_type: ArgType::OptArg,
            kind: Kind::Enum(GLOBAL_PLUGIN_TYPELIB_NAMES),
            default: Value::Uint(plugin.default_load_option as u64),
            target: Target::Plugin(plugin),
            is_plugin_name: false,
        }
    }

    /// Its value is held somewhere: `my_option::value`.
    fn has_place(&self) -> bool {
        !matches!(self.target, Target::Var(v) if v.has_no_place())
    }

    fn value(&self) -> Value {
        match self.target {
            Target::Var(v) => v.stored_global_value(),
            Target::Plugin(p) => Value::Uint(p.load_option() as u64),
        }
    }

    fn put(&self, value: &Value) {
        match self.target {
            Target::Var(v) => v.store_global(value),
            Target::Plugin(p) => p.set_load_option(match value.as_u64() {
                0 => LoadOption::Off,
                1 => LoadOption::On,
                2 => LoadOption::Force,
                _ => LoadOption::ForcePlusPermanent,
            }),
        }
    }
}

/// The value of an option. That a word such as `--skip-…` gives one is something else than the text `0`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Argument<'a> {
    None,
    Enabled,
    Disabled,
    Text(&'a [u8]),
}

impl<'a> Argument<'a> {
    /// `None` when there is no value.
    pub fn text(self) -> Option<&'a [u8]> {
        match self {
            Argument::None => None,
            Argument::Enabled => Some(b"1"),
            Argument::Disabled => Some(b"0"),
            Argument::Text(t) => Some(t),
        }
    }

    fn is_zero(self) -> bool {
        self.text() == Some(b"0")
    }
}

/// The program ends with this code.
pub type ExitCode = i32;
pub const EXIT_UNSPECIFIED_ERROR: ExitCode = 1;
const EXIT_UNKNOWN_OPTION: ExitCode = 2;
const EXIT_NO_ARGUMENT_ALLOWED: ExitCode = 4;
const EXIT_ARGUMENT_REQUIRED: ExitCode = 5;
const EXIT_UNKNOWN_VARIABLE: ExitCode = 7;
const EXIT_UNKNOWN_SUFFIX: ExitCode = 9;
const EXIT_NO_PTR_TO_VARIABLE: ExitCode = 10;
const EXIT_ARGUMENT_INVALID: ExitCode = 13;

/// `my_get_one_option`: runs after an option has its value; `Err` ends the program.
pub type GetOneOption<'a> = dyn FnMut(&MyOption, Argument<'_>) -> Result<(), Logged> + 'a;

/// `my_getopt_skip_unknown`
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Unknown {
    Skip,
    IsError,
}

/// `getopt_compare_strings`: `-` and `_` are the same.
fn same_name(a: &[u8], b: &[u8]) -> bool {
    let dash = |c: u8| if c == b'_' { b'-' } else { c };
    a.len() == b.len() && a.iter().zip(b).all(|(&a, &b)| dash(a) == dash(b))
}

/// `findopt`: the whole name.
fn findopt<'a>(options: &'a [MyOption], name: &[u8]) -> Option<&'a MyOption> {
    options.iter().find(|o| same_name(o.name.as_bytes(), name))
}

/// `get_bool_argument`
pub fn get_bool_argument(text: &[u8]) -> Option<bool> {
    let is = |names: [&str; 3]| names.iter().any(|n| n.as_bytes().eq_ignore_ascii_case(text));
    match () {
        () if is(["true", "on", "1"]) => Some(true),
        () if is(["false", "off", "0"]) => Some(false),
        () => None,
    }
}

/// `eval_num_suffix`: a whole number with K, M, G, T, P or E behind it. The error is reported.
pub fn eval_num_suffix(text: &[u8], signed: bool, name: &str) -> Result<i128, Logged> {
    let range = || {
        let code = if signed {
            EE_INCORRECT_INT_VALUE_FOR_OPTION
        } else {
            EE_INCORRECT_UINT_VALUE_FOR_OPTION
        };
        log_err!(ERROR_LEVEL, code, text);
        Logged
    };
    let trimmed = text.trim_ascii_start();
    let digits = trimmed
        .strip_prefix(b"-")
        .or(trimmed.strip_prefix(b"+"))
        .unwrap_or(trimmed);
    let end = digits.iter().position(|c| !c.is_ascii_digit()).unwrap_or(digits.len());
    let number = digits[..end]
        .iter()
        .fold(0i128, |n, d| (n * 10 + i128::from(d - b'0')).min(1 << 100));
    let shift = match digits.get(end) {
        None => 0,
        Some(b'k' | b'K') => 10,
        Some(b'm' | b'M') => 20,
        Some(b'g' | b'G') => 30,
        Some(b't' | b'T') => 40,
        Some(b'p' | b'P') => 50,
        Some(b'e' | b'E') => 60,
        Some(&c) => {
            log_err!(ERROR_LEVEL, EE_UNKNOWN_SUFFIX_FOR_VARIABLE, u32::from(c), name, text);
            return Err(Logged);
        }
    };
    let result = if trimmed.starts_with(b"-") { -number } else { number } << shift;
    let fits = match signed {
        true => i64::try_from(result).is_ok(),
        false => u64::try_from(result).is_ok(),
    };
    fits.then_some(result).ok_or_else(range)
}

/// `getopt_ll`, `getopt_ull`, `getopt_double`: the number in the limits of the option, with a warning when it was not.
fn number_of(option: &MyOption, text: &[u8]) -> Result<Value, Logged> {
    let Target::Var(var) = option.target else {
        return Err(Logged);
    };
    let name = option.name.as_str();
    Ok(match option.kind {
        Kind::Int(min, max, _) | Kind::Long(min, max, _) | Kind::Longlong(min, max, _) => {
            let given = eval_num_suffix(text, true, name)? as i64;
            let fixed = limit_signed(var, given);
            // Rounding to whole blocks is silent.
            if given < min || max != 0 && given > max {
                let (given, fixed) = (given.to_string(), fixed.to_string());
                log_err!(WARNING_LEVEL, EE_ADJUSTED_SIGNED_VALUE_FOR_OPTION, name, &given, &fixed);
            }
            Value::Int(fixed)
        }
        Kind::Uint(min, max, _) | Kind::Ulong(min, max, _) | Kind::Ulonglong(min, max, _) => {
            let given = if text.trim_ascii_start().starts_with(b"-") {
                let least = min.to_string();
                log_err!(
                    WARNING_LEVEL,
                    EE_ADJUSTED_ULONGLONG_VALUE_FOR_OPTION,
                    name,
                    text,
                    &least
                );
                min
            } else {
                eval_num_suffix(text, false, name)? as u64
            };
            let fixed = limit_unsigned(var, given);
            let of_type = if matches!(option.kind, Kind::Uint(..)) {
                u32::MAX.into()
            } else {
                u64::MAX
            };
            if given < min || max != 0 && given > max || given > of_type {
                let (given, fixed) = (given.to_string(), fixed.to_string());
                log_err!(
                    WARNING_LEVEL,
                    EE_ADJUSTED_UNSIGNED_VALUE_FOR_OPTION,
                    name,
                    &given,
                    &fixed
                );
            }
            Value::Uint(fixed)
        }
        Kind::Double(min, max) => {
            let given = std::str::from_utf8(text).ok().and_then(|t| t.trim_start().parse().ok());
            let Some(given) = given else {
                log_err!(ERROR_LEVEL, EE_INVALID_DECIMAL_VALUE_FOR_OPTION, name);
                return Err(Logged);
            };
            let fixed = limit_double(min, max, given);
            if fixed != given {
                log_err!(WARNING_LEVEL, EE_ADJUSTED_DOUBLE_VALUE_FOR_OPTION, name, given, fixed);
            }
            Value::Double(fixed)
        }
        _ => return Err(Logged),
    })
}

/// The names of an enumeration, or the number of one.
fn index_of(names: &[&'static str], text: &[u8]) -> Option<u64> {
    let names: Vec<&str> = names.to_vec();
    let lower = |n: &&str| n.len() >= text.len() && n.as_bytes()[..text.len()].eq_ignore_ascii_case(text);
    let whole = names.iter().position(|n| n.as_bytes().eq_ignore_ascii_case(text));
    let mut parts = names.iter().enumerate().filter(|(_, n)| lower(n)).map(|(i, _)| i);
    let part = match (parts.next(), parts.next()) {
        (Some(i), None) => Some(i),
        (Some(_), Some(_)) if whole.is_none() => return None,
        _ => None,
    };
    let number = || {
        std::str::from_utf8(text)
            .ok()?
            .parse()
            .ok()
            .filter(|&n: &u64| n < names.len() as u64)
    };
    whole.or(part).map(|i| i as u64).or_else(number)
}

/// The value of an option that INSTALL COMPONENT … SET has
pub fn set_option(var: &'static SysVar, text: &[u8]) -> Result<(), Logged> {
    let progname = crate::options::program_name();
    let mut parser = Parser {
        progname: progname.as_bytes(),
        options: &[],
        get_one: &mut |_, _| Ok(()),
    };
    let set = parser.set(&MyOption::of_var(var), Argument::Text(text), false, None);
    set.map_err(|_| Logged)
}

/// The value of an option by its type; `None` leaves the one it has.
fn value_of(option: &MyOption, argument: Argument<'_>) -> Result<Option<Value>, ExitCode> {
    let text = argument.text().unwrap_or(b"1");
    let given = !matches!(argument, Argument::None | Argument::Enabled);
    let need = |v: Option<u64>| v.map(Value::Uint).ok_or(EXIT_ARGUMENT_INVALID);
    Ok(Some(match option.kind {
        Kind::NoValue() => return Ok(None),
        Kind::Bool() | Kind::Bit(..) => Value::Bool(get_bool_argument(text).unwrap_or_else(|| {
            log_err!(WARNING_LEVEL, EE_INCORRECT_BOOLEAN_VALUE_FOR_OPTION, &option.name, text);
            false
        })),
        Kind::Int(..)
        | Kind::Long(..)
        | Kind::Longlong(..)
        | Kind::Uint(..)
        | Kind::Ulong(..)
        | Kind::Ulonglong(..)
        | Kind::Double(..) => number_of(option, text).map_err(|Logged| EXIT_UNKNOWN_SUFFIX)?,
        Kind::Enum(names) => need(index_of(names, text))?,
        Kind::MultiEnum(names, more) => {
            let also = more
                .iter()
                .find(|m| m.0.as_bytes().eq_ignore_ascii_case(text))
                .map(|m| m.1);
            need(
                find_type(names, text, false)
                    .map(|i| i as u64)
                    .or(also)
                    .or_else(|| index_of(names, text)),
            )?
        }
        Kind::Set(names) => {
            let number = || {
                std::str::from_utf8(text)
                    .ok()?
                    .parse()
                    .ok()
                    .filter(|&n: &u64| n >> 1 < 1 << (names.len() - 1))
            };
            need(find_set(names, text).ok().or_else(number))?
        }
        Kind::Flagset(names) => {
            let (current, default) = (option.value().as_u64(), option.default.as_u64());
            need(find_set_from_flags(names, current, default, text).ok())?
        }
        _ if !given => return Ok(None),
        Kind::Have() => need(find_type(session::sys_vars::HAVE_NAMES, text, false).map(|i| i as u64))?,
        Kind::Csname() => need(session::charset::get_charset_by_csname(text).map(|c| c.number.into()))?,
        Kind::Collation() => need(session::charset::get_charset_by_name(text).map(|c| c.number.into()))?,
        Kind::Locale() => need(session::sql_locale::my_locale_by_name(text).map(|l| l.number.into()))?,
        Kind::Str() | Kind::Engine() | Kind::TimeZone() | Kind::Gtid() => Value::Str(text.into()),
    }))
}

struct Parser<'a> {
    progname: &'a [u8],
    options: &'a [MyOption],
    get_one: &'a mut GetOneOption<'a>,
}

impl<'a> Parser<'a> {
    /// `setval`, then `get_one_option`. `cache` is the name of a key cache of its own, `maximum` sets
    /// `max_system_variables`.
    fn set(
        &mut self,
        option: &MyOption,
        argument: Argument<'_>,
        maximum: bool,
        cache: Option<&str>,
    ) -> Result<(), ExitCode> {
        let text = argument.text().unwrap_or(b"1");
        let numbers = matches!(
            option.kind,
            Kind::Int(..)
                | Kind::Uint(..)
                | Kind::Long(..)
                | Kind::Ulong(..)
                | Kind::Longlong(..)
                | Kind::Ulonglong(..)
                | Kind::Double(..)
                | Kind::Enum(_)
        );
        if text.is_empty() && numbers {
            log_err!(ERROR_LEVEL, EE_OPTION_WITH_EMPTY_VALUE, self.progname, &option.name);
            return Err(EXIT_ARGUMENT_REQUIRED);
        }
        if option.has_place() {
            let of_session = match option.target {
                Target::Var(v) if !v.is_global() && !v.is_session_only() => Some(v),
                _ => None,
            };
            if maximum && of_session.is_none() {
                log_err!(
                    ERROR_LEVEL,
                    EE_FAILED_TO_ASSIGN_MAX_VALUE_TO_OPTION,
                    self.progname,
                    &option.name
                );
                return Err(EXIT_NO_PTR_TO_VARIABLE);
            }
            let value = value_of(option, argument).inspect_err(|_| {
                log_err!(
                    ERROR_LEVEL,
                    EE_FAILED_TO_SET_OPTION_VALUE,
                    self.progname,
                    text,
                    &option.name
                );
            })?;
            match (value, cache, of_session) {
                (Some(value), Some(cache), _) => {
                    let which = KEY_CACHE_VARIABLES
                        .iter()
                        .position(|v| same_name(v.as_bytes(), option.name.as_bytes()));
                    set_key_cache_parameter(cache, which.expect("checked"), value.as_u64());
                }
                (Some(value), None, Some(var)) if maximum => {
                    if option.value().as_f64() > value.as_f64() {
                        option.put(&value);
                    }
                    var.change_state(|s| s.maximum = Some(value));
                }
                (Some(value), None, _) => option.put(&value),
                (None, ..) => {}
            }
        }
        if let Target::Var(var) = option.target {
            set_variable_source(var);
        }
        (self.get_one)(option, argument).map_err(|Logged| EXIT_UNSPECIFIED_ERROR)
    }

    /// Finds the option of a word that begins with `--`, through the prefixes.
    fn find<'w>(&self, word: &'w [u8]) -> Found<'a, 'w> {
        let (mut name, mut argument) = match word.iter().position(|&c| c == b'=') {
            Some(i) => (&word[..i], Argument::Text(&word[i + 1..])),
            None => (word, Argument::None),
        };
        // check_struct_option: `cache.key_buffer_size`
        let mut cache = None;
        if let Some(dot) = name.iter().skip(1).position(|&c| c == b'.').map(|i| i + 1) {
            let rest = &name[dot + 1..];
            if KEY_CACHE_VARIABLES
                .iter()
                .any(|v| v.as_bytes().eq_ignore_ascii_case(rest))
            {
                cache = Some(String::from_utf8_lossy(&name[..dot]).into_owned());
                name = rest;
            }
        }
        let must_be_var = argument != Argument::None;
        let (mut maximum, mut loose) = (false, false);
        let mut option = findopt(self.options, name);
        while option.is_none() {
            let prefixes: [&[u8]; 5] = [b"skip", b"disable", b"enable", b"maximum", b"loose"];
            let strip = |p: &[u8]| {
                name.strip_prefix(p)?
                    .strip_prefix(b"-")
                    .or(name.strip_prefix(p)?.strip_prefix(b"_"))
            };
            let Some((i, rest)) = prefixes.iter().enumerate().find_map(|(i, p)| Some((i, strip(p)?))) else {
                break;
            };
            name = rest;
            loose |= i == 4;
            option = findopt(self.options, name);
            if option.is_some() {
                match i {
                    0 | 1 if argument.is_zero() => argument = Argument::Enabled,
                    0 | 1 => argument = Argument::Disabled,
                    2 if argument.is_zero() => argument = Argument::Disabled,
                    2 => argument = Argument::Enabled,
                    3 => maximum = true,
                    _ => {}
                }
            }
        }
        Found {
            option,
            argument,
            maximum,
            loose,
            cache,
            must_be_var,
        }
    }
}

struct Found<'o, 'w> {
    option: Option<&'o MyOption>,
    argument: Argument<'w>,
    maximum: bool,
    loose: bool,
    cache: Option<String>,
    must_be_var: bool,
}

/// `my_handle_options`: sets the options that are known, and takes them out of the words. `words[0]` is the program.
pub fn handle_options<'a>(
    words: &mut Vec<Word>,
    options: &'a [MyOption],
    unknown: Unknown,
    get_one: &'a mut GetOneOption<'a>,
) -> Result<(), ExitCode> {
    let given = std::mem::take(words);
    let Some((Word::Text(progname), rest)) = given.split_first() else {
        return Ok(());
    };
    words.push(given[0].clone());
    let mut parser = Parser {
        progname,
        options,
        get_one,
    };
    let mut is_cmdline = !rest.contains(&Word::ArgsSeparator);
    let mut at = 0;
    let mut end_of_options = false;
    while at < rest.len() {
        let first = at;
        let word = &rest[at];
        at += 1;
        let Word::Text(text) = word else {
            is_cmdline |= *word == Word::ArgsSeparator;
            if unknown == Unknown::Skip {
                words.push(word.clone());
            }
            continue;
        };
        // The value of an option that needs one may be the next word, on the command line.
        let mut next = || match rest.get(at) {
            Some(Word::Text(next)) if is_cmdline => {
                at += 1;
                Some(next.as_slice())
            }
            _ => None,
        };
        match text.strip_prefix(b"--") {
            _ if end_of_options => words.push(word.clone()),
            Some(b"") => end_of_options = true,
            Some(name) => {
                let found = parser.find(name);
                let Some(option) = found.option else {
                    if unknown == Unknown::Skip {
                        words.extend_from_slice(&rest[first..at]);
                        continue;
                    }
                    let (code, exit) = match found.must_be_var {
                        true => (EE_UNKNOWN_VARIABLE, EXIT_UNKNOWN_VARIABLE),
                        false => (EE_UNKNOWN_OPTION, EXIT_UNKNOWN_OPTION),
                    };
                    let level = if found.loose { WARNING_LEVEL } else { ERROR_LEVEL };
                    log_err!(level, code, name);
                    if found.loose {
                        continue;
                    }
                    return Err(exit);
                };
                let mut argument = found.argument;
                let is_bool = matches!(option.kind, Kind::Bool() | Kind::Bit(..));
                match option.arg_type {
                    ArgType::NoArg if argument != Argument::None && !is_bool => {
                        log_err!(ERROR_LEVEL, EE_OPTION_WITHOUT_ARGUMENT, progname, &option.name);
                        return Err(EXIT_NO_ARGUMENT_ALLOWED);
                    }
                    ArgType::NoArg if is_bool => {
                        if let Argument::Text(text) = argument {
                            let Some(on) = get_bool_argument(text) else {
                                let args = [progname.into(), (&option.name).into(), text.into()];
                                let code = EE_OPTION_IGNORED_DUE_TO_INVALID_VALUE;
                                error_log::log_message(WARNING_LEVEL, code, "Server", &args);
                                continue;
                            };
                            argument = if on { Argument::Enabled } else { Argument::Disabled };
                        }
                        if argument == Argument::None {
                            argument = Argument::Enabled;
                        }
                    }
                    ArgType::ReqArg if argument == Argument::None => {
                        let Some(next) = next() else {
                            log_err!(ERROR_LEVEL, EE_OPTION_REQUIRES_ARGUMENT, progname, &option.name);
                            return Err(EXIT_ARGUMENT_REQUIRED);
                        };
                        argument = Argument::Text(next);
                    }
                    _ => {}
                }
                let (maximum, cache) = (found.maximum, found.cache);
                parser.set(option, argument, maximum, cache.as_deref())?;
            }
            // The letters behind one `-`.
            None if text.len() > 1 && text[0] == b'-' => {
                for i in 1..text.len() {
                    let letter = text[i];
                    let Some(option) = options.iter().find(|o| o.short == letter && letter != 0) else {
                        if unknown == Unknown::Skip {
                            // What is left of the word is tried in the next turn.
                            words.push(Word::Text([b"-", &text[i..]].concat()));
                            break;
                        }
                        log_err!(ERROR_LEVEL, EE_UNKNOWN_SHORT_OPTION, progname, u32::from(letter));
                        return Err(EXIT_UNKNOWN_OPTION);
                    };
                    let behind = &text[i + 1..];
                    let argument = match option.arg_type {
                        ArgType::NoArg if matches!(option.kind, Kind::Bool()) => Argument::Enabled,
                        ArgType::NoArg => Argument::None,
                        _ if !behind.is_empty() => Argument::Text(behind),
                        ArgType::OptArg => Argument::None,
                        ArgType::ReqArg => match next() {
                            Some(next) => Argument::Text(next),
                            None => {
                                let args = [progname.into(), u32::from(letter).into()];
                                let code = EE_SHORT_OPTION_REQUIRES_ARGUMENT;
                                error_log::log_message(ERROR_LEVEL, code, "Server", &args);
                                return Err(EXIT_ARGUMENT_REQUIRED);
                            }
                        },
                    };
                    parser.set(option, argument, false, None)?;
                    if option.arg_type != ArgType::NoArg {
                        break;
                    }
                }
            }
            None => words.push(word.clone()),
        }
    }
    Ok(())
}

/// `my_print_help`: name, value and comment of every option, in lines of 79 characters.
pub fn my_print_help(options: &[MyOption]) -> String {
    const NAME_SPACE: usize = 22;
    const COMMENT_SPACE: usize = 57;
    let mut out = String::new();
    for option in options {
        let mut line = match option.short {
            0 => String::from("  "),
            c => format!("  -{}, ", char::from(c)),
        };
        line += &format!("--{}", option.name);
        let optional = option.arg_type == ArgType::OptArg;
        let what = match option.kind {
            Kind::Bool() | Kind::Bit(..) => "",
            _ if option.arg_type == ArgType::NoArg => "",
            Kind::Int(..)
            | Kind::Uint(..)
            | Kind::Long(..)
            | Kind::Ulong(..)
            | Kind::Longlong(..)
            | Kind::Ulonglong(..)
            | Kind::Double(..) => "#",
            _ => "name",
        };
        line += &match (what, optional) {
            ("", _) => " ".to_string(),
            (w, true) => format!("[={w}] "),
            (w, false) => format!("={w} "),
        };
        out += &line;
        let mut column = line.len();
        if column > NAME_SPACE && !option.comment.is_empty() {
            out.push('\n');
            column = 0;
        }
        let indent = |n: usize| " ".repeat(NAME_SPACE.saturating_sub(n));
        out += &indent(column);
        let mut comment = option.comment.as_bytes();
        while comment.len() > COMMENT_SPACE {
            let at = (1..=COMMENT_SPACE).rev().find(|&i| comment[i] == b' ');
            let (end, next) = at.map_or((COMMENT_SPACE - 1, COMMENT_SPACE - 1), |i| (i, i + 1));
            out += &String::from_utf8_lossy(&comment[..end]);
            comment = &comment[next..];
            out.push('\n');
            out += &indent(0);
        }
        out += &String::from_utf8_lossy(comment);
        out.push('\n');
        if matches!(option.kind, Kind::Bool() | Kind::Bit(..)) && option.default == Value::Bool(true) {
            out += &format!(
                "{}(Defaults to on; use --skip-{} to disable.)\n",
                indent(0),
                option.name
            );
        }
    }
    out
}

/// `my_print_variables`: the values that the options have now.
pub fn my_print_variables(options: &[MyOption]) -> String {
    let name_space = options.iter().map(|o| o.name.len() + 1).max().unwrap_or(0).max(34);
    let mut out = String::from("\nVariables (--variable-name=value)\n");
    out += &format!(
        "{:name_space$}Value (after reading options)\n",
        "and boolean options {FALSE|TRUE}"
    );
    out.extend((1..75).map(|i| if i == name_space { ' ' } else { '-' }));
    out.push('\n');
    for option in options.iter().filter(|o| o.has_place()) {
        let raw = option.value();
        let text = match (option.kind, &raw) {
            (_, Value::Null) => "(No default value)".into(),
            (_, Value::Bool(on)) => if *on { "TRUE" } else { "FALSE" }.into(),
            (_, Value::Double(d)) => String::from_utf8_lossy(&errors::format("%g", &[(*d).into()])).into_owned(),
            (Kind::Enum(names), v) => names.get(v.as_u64() as usize).copied().unwrap_or("").into(),
            _ => match option.target {
                Target::Var(v) => String::from_utf8_lossy(&v.to_text(raw)).into_owned(),
                Target::Plugin(_) => String::new(),
            },
        };
        out += &format!("{:name_space$}{text}\n", option.name);
    }
    out
}
