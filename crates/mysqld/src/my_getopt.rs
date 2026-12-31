// Copyright (c) 2002, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, mysys/my_getopt.cc.

//! The command line. The options are the system variables (`session::system_variables::all_definitions`) and those that
//! are none. Missing: the options without a variable but for the few below, `--help`, named key caches, option files.

use session::set_var::{find_set, find_set_from_flags, find_type, limit_double, limit_signed, limit_unsigned};
use session::sys_vars::{ArgType, Kind, SysVar, Value};
use session::system_variables::{VariableSource, all_definitions};

#[derive(Debug, Default)]
pub struct Options {
    pub version: bool,
    /// Texts for the error log, which is open only later.
    pub warnings: Vec<String>,
}

/// An option that is no variable.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Extra {
    Version,
    /// Taken and without effect here.
    NoDefaults,
}

#[derive(Clone, Copy)]
enum Target {
    Var(&'static SysVar),
    Extra(Extra),
}

impl Target {
    fn name(self) -> String {
        match self {
            Target::Var(v) => v.name.replace('_', "-"),
            Target::Extra(Extra::Version) => "version".into(),
            Target::Extra(Extra::NoDefaults) => "no-defaults".into(),
        }
    }

    fn arg_type(self) -> ArgType {
        match self {
            Target::Var(v) => v.props.cmd.unwrap_or(ArgType::NoArg),
            Target::Extra(_) => ArgType::NoArg,
        }
    }
}

/// `findopt`: the whole name; `-` and `_` are the same.
fn findopt(name: &str) -> Option<Target> {
    let name = name.replace('-', "_");
    match name.as_str() {
        "version" => return Some(Target::Extra(Extra::Version)),
        "no_defaults" => return Some(Target::Extra(Extra::NoDefaults)),
        _ => {}
    }
    all_definitions()
        .iter()
        .find(|v| v.name == name && v.props.cmd.is_some())
        .map(Target::Var)
}

/// `get_bool_argument`
fn get_bool_argument(text: &str) -> Option<bool> {
    match text.to_ascii_lowercase().as_str() {
        "true" | "on" | "1" => Some(true),
        "false" | "off" | "0" => Some(false),
        _ => None,
    }
}

/// `eval_num_suffix`: a whole number with K, M, G, T, P or E behind it. `Err` has MySQL's message.
fn eval_num_suffix(text: &str, signed: bool, name: &str) -> Result<i128, String> {
    let kind = if signed { "" } else { "unsigned " };
    let range = || format!("Incorrect {kind}integer value: '{text}'.");
    let trimmed = text.trim_start();
    let digits = trimmed.trim_start_matches(['+', '-']);
    let end = digits.find(|c: char| !c.is_ascii_digit()).unwrap_or(digits.len());
    let number: i128 = if end == 0 {
        0
    } else {
        digits[..end].parse().map_err(|_| range())?
    };
    let shift = match digits[end..].chars().next() {
        None => 0,
        Some('k' | 'K') => 10,
        Some('m' | 'M') => 20,
        Some('g' | 'G') => 30,
        Some('t' | 'T') => 40,
        Some('p' | 'P') => 50,
        Some('e' | 'E') => 60,
        Some(c) => {
            return Err(format!(
                "Unknown suffix '{c}' used for variable '{name}' (value '{text}')."
            ));
        }
    };
    let negative = trimmed.starts_with('-');
    if number > u64::MAX.into() {
        return Err(range());
    }
    let result = if negative { -(number << shift) } else { number << shift };
    // `strtoull` takes a negative number and turns it round.
    let result = if negative && !signed && shift == 0 {
        i128::from(result as u64)
    } else {
        result
    };
    let fits = if signed {
        i64::try_from(result).is_ok()
    } else {
        u64::try_from(result).is_ok()
    };
    fits.then_some(result).ok_or_else(range)
}

struct Parser {
    progname: String,
    options: Options,
}

impl Parser {
    /// `setval`: the value of a variable from its text; `None` when the text is missing and the variable stays as it is.
    fn value_of(&mut self, var: &'static SysVar, argument: Option<&str>) -> Result<Option<Value>, String> {
        let name = var.name.replace('_', "-");
        let progname = self.progname.clone();
        let wrong = |text: &str| format!("{progname}: Error while setting value '{text}' to '{name}'.");
        let is_text = matches!(
            var.kind,
            Kind::Str() | Kind::Csname() | Kind::Collation() | Kind::Locale()
        );
        if argument.is_none() && (is_text || matches!(var.kind, Kind::Engine() | Kind::TimeZone() | Kind::Gtid())) {
            return Ok(None);
        }
        let text = argument.unwrap_or("1");
        let counts = !matches!(var.kind, Kind::Bool() | Kind::Bit(..) | Kind::Set(_) | Kind::Flagset(_));
        if text.is_empty() && counts && !is_text {
            return Err(format!("{progname}: Empty value for '{name}' specified."));
        }
        let adjusted = |given: String, fixed: String, kind: &str| {
            (given != fixed).then(|| format!("option '{name}': {kind}value {given} adjusted to {fixed}."))
        };
        let mut warning = None;
        let index = |names: &[&str]| -> Option<u64> {
            let number = || text.parse().ok().filter(|&n: &u64| n < names.len() as u64);
            names
                .iter()
                .position(|n| n.eq_ignore_ascii_case(text))
                .map(|i| i as u64)
                .or_else(number)
        };
        let value = match var.kind {
            Kind::Bool() | Kind::Bit(..) => Value::Bool(get_bool_argument(text).unwrap_or_else(|| {
                warning = Some(format!(
                    "option '{name}': boolean value '{text}' was not recognized. Set to OFF."
                ));
                false
            })),
            Kind::Int(..) | Kind::Long(..) | Kind::Longlong(..) => {
                let given = eval_num_suffix(text, true, &name).map_err(|e| format!("{e}\n{}", wrong(text)))? as i64;
                let fixed = limit_signed(var, given);
                warning = adjusted(given.to_string(), fixed.to_string(), "signed ");
                Value::Int(fixed)
            }
            Kind::Uint(..) | Kind::Ulong(..) | Kind::Ulonglong(..) => {
                let given = eval_num_suffix(text, false, &name).map_err(|e| format!("{e}\n{}", wrong(text)))? as u64;
                let fixed = limit_unsigned(var, given);
                warning = adjusted(given.to_string(), fixed.to_string(), "unsigned ");
                Value::Uint(fixed)
            }
            Kind::Double(min, max) => {
                let given: f64 = text.parse().map_err(|_| wrong(text))?;
                Value::Double(limit_double(min, max, given))
            }
            Kind::Enum(names) => Value::Uint(index(names).ok_or_else(|| wrong(text))?),
            Kind::MultiEnum(names, more) => {
                let other = || more.iter().find(|m| m.0.eq_ignore_ascii_case(text)).map(|m| m.1);
                Value::Uint(index(names).or_else(other).ok_or_else(|| wrong(text))?)
            }
            Kind::Set(names) => {
                let number = || text.parse().ok().filter(|&n: &u64| n >> 1 < 1 << (names.len() - 1));
                let set = find_set(names, text.as_bytes()).ok().or_else(number);
                Value::Uint(set.ok_or_else(|| wrong(text))?)
            }
            Kind::Flagset(names) => {
                let (current, default) = (var.stored_global_value().as_u64(), var.compiled_default().as_u64());
                let set = find_set_from_flags(names, current, default, text.as_bytes());
                Value::Uint(set.map_err(|_| wrong(text))?)
            }
            Kind::Have() => {
                Value::Uint(find_type(session::sys_vars::HAVE_NAMES, text.as_bytes(), false).map_or(0, |i| i as u64))
            }
            Kind::Csname() | Kind::Collation() => {
                use session::charset::*;
                let named = if matches!(var.kind, Kind::Csname()) {
                    get_charset_by_csname(text.as_bytes())
                } else {
                    get_charset_by_name(text.as_bytes())
                };
                Value::Uint(named.ok_or_else(|| wrong(text))?.number.into())
            }
            Kind::Locale() => {
                let locale = session::sql_locale::my_locale_by_name(text.as_bytes());
                Value::Uint(locale.ok_or_else(|| wrong(text))?.number.into())
            }
            Kind::Str() | Kind::Engine() | Kind::TimeZone() | Kind::Gtid() => Value::Str(text.as_bytes().into()),
        };
        self.options.warnings.extend(warning);
        Ok(Some(value))
    }

    fn set(&mut self, target: Target, argument: Option<&str>, maximum: bool) -> Result<(), String> {
        let var = match target {
            Target::Extra(Extra::Version) => {
                self.options.version = true;
                return Ok(());
            }
            Target::Extra(Extra::NoDefaults) => return Ok(()),
            Target::Var(var) => var,
        };
        let Some(value) = self.value_of(var, argument)? else {
            return Ok(());
        };
        if maximum {
            if var.is_global() || var.is_session_only() {
                let name = target.name();
                return Err(format!("{}: Maximum value of '{name}' cannot be set.", self.progname));
            }
            var.change_state(|s| s.maximum = Some(value));
            return Ok(());
        }
        var.store_global(&value);
        var.change_state(|s| s.source = VariableSource::CommandLine);
        Ok(())
    }

    /// An option that begins with `--`; `next` gives the word behind it.
    fn long(&mut self, option: &str, next: &mut dyn FnMut() -> Option<String>) -> Result<(), String> {
        let (mut name, mut value) = match option.split_once('=') {
            Some((n, v)) => (n, Some(v)),
            None => (option, None),
        };
        let (had_value, mut maximum, mut loose) = (value.is_some(), false, false);
        let mut found = findopt(name);
        while found.is_none() {
            let rest = |prefix: &str| name.strip_prefix(prefix)?.strip_prefix(['-', '_']);
            let prefixes = ["skip", "disable", "enable", "maximum", "loose"];
            let Some((i, rest)) = prefixes.iter().enumerate().find_map(|(i, p)| Some((i, rest(p)?))) else {
                break;
            };
            name = rest;
            loose |= i == 4;
            found = findopt(name);
            if found.is_some() {
                match i {
                    0 | 1 => value = Some(if value == Some("0") { "1" } else { "0" }),
                    2 => value = Some(if value == Some("0") { "0" } else { "1" }),
                    3 => maximum = true,
                    _ => {}
                }
            }
        }
        let Some(target) = found else {
            let text = if had_value {
                format!("unknown variable '{option}'.")
            } else {
                format!("unknown option '--{option}'.")
            };
            if loose {
                self.options.warnings.push(text);
                return Ok(());
            }
            return Err(text);
        };
        let is_bool = matches!(target, Target::Var(v) if matches!(v.kind, Kind::Bool() | Kind::Bit(..)));
        let progname = &self.progname;
        match target.arg_type() {
            ArgType::NoArg if value.is_some() && !is_bool => Err(format!(
                "{progname}: option '--{}' cannot take an argument.",
                target.name()
            )),
            ArgType::ReqArg if value.is_none() => {
                let missing = format!("{progname}: option '--{}' requires an argument.", target.name());
                let argument = next().ok_or(missing)?;
                self.set(target, Some(&argument), maximum)
            }
            _ => self.set(target, value, maximum),
        }
    }

    /// The letters behind one `-`.
    fn short(&mut self, letters: &str, next: &mut dyn FnMut() -> Option<String>) -> Result<(), String> {
        for (i, letter) in letters.char_indices() {
            let known = all_definitions()
                .iter()
                .find(|v| v.props.short != 0 && char::from(v.props.short) == letter);
            let target = match known {
                Some(v) => Target::Var(v),
                None if letter == 'V' => Target::Extra(Extra::Version),
                None => return Err(format!("{}: unknown option '-{letter}'.", self.progname)),
            };
            let rest = &letters[i + letter.len_utf8()..];
            match target.arg_type() {
                ArgType::NoArg => self.set(target, None, false)?,
                _ if !rest.is_empty() => return self.set(target, Some(rest), false),
                ArgType::OptArg => self.set(target, None, false)?,
                ArgType::ReqArg => {
                    let missing = format!("{}: option '-{letter}' requires an argument.", self.progname);
                    let argument = next().ok_or(missing)?;
                    return self.set(target, Some(&argument), false);
                }
            }
        }
        Ok(())
    }
}

/// `my_handle_options`: sets the variables; `args[0]` is the program. `Err` is the message it stops with.
pub fn handle_options(args: &[Vec<u8>]) -> Result<Options, String> {
    let mut words = args.iter().map(|a| String::from_utf8_lossy(a).into_owned());
    let mut parser = Parser {
        progname: words.next().unwrap_or_default(),
        options: Options::default(),
    };
    while let Some(word) = words.next() {
        let mut next = || words.next();
        match word.strip_prefix("--") {
            Some("") => break,
            Some(option) => parser.long(option, &mut next)?,
            None if word.len() > 1 && word.starts_with('-') => parser.short(&word[1..], &mut next)?,
            // Arguments that are no options: `ER_TOO_MANY_ARGUMENTS`, once the log is there.
            None => return Err(format!("Too many arguments (first extra is '{word}').")),
        }
    }
    if let Some(extra) = words.next() {
        return Err(format!("Too many arguments (first extra is '{extra}')."));
    }
    Ok(parser.options)
}
