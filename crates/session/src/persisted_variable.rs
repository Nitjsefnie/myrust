// Copyright (c) 2016, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/persisted_variable.cc.

//! `mysqld-auto.cnf`: the variables that SET PERSIST and SET PERSIST_ONLY keep for the next start, and RESET PERSIST
//! forgets. The file is JSON of one fixed shape. Missing: encrypting the sensitive ones, for which a keyring is needed.

use crate::set_var::{SetValue, SetVar, VarType, check_priv, set_variable};
use crate::sql_error::{Reported, Severity};
use crate::sys_vars::{Kind, SysVar};
use crate::system_variables::{GLOBAL, VariableSource, all_definitions, find_definition, find_sys_var};
use crate::thd::Thd;
use error_log::{ERROR_LEVEL, Logged, WARNING_LEVEL, log_err};
use errors::*;
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::sync::{Mutex, MutexGuard};

/// `st_persist_var`
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PersistVar {
    pub value: String,
    pub timestamp: u64,
    pub user: String,
    pub host: String,
}

/// When and how a variable is set at the start, as the names of the parts of the file.
const SECTIONS: [&str; 6] = [
    // JSON objects are sorted by the length of the key, then by its bytes.
    "mysql_static_variables",
    "mysql_dynamic_variables",
    "mysql_static_sensitive_variables",
    "mysql_dynamic_sensitive_variables",
    "mysql_static_parse_early_variables",
    "mysql_dynamic_parse_early_variables",
];
const STATIC: usize = 0;
const DYNAMIC: usize = 1;
const STATIC_SENSITIVE: usize = 2;
const DYNAMIC_SENSITIVE: usize = 3;
const STATIC_EARLY: usize = 4;
const DYNAMIC_EARLY: usize = 5;

/// A key of a JSON object: length first.
type Key = (usize, String);

#[derive(Default)]
struct Cache {
    sections: [BTreeMap<Key, PersistVar>; 6],
    filename: String,
    /// `persisted_globals_load`, and no `--no-defaults`.
    load: bool,
}

static CACHE: Mutex<Option<Cache>> = Mutex::new(None);

struct Locked(MutexGuard<'static, Option<Cache>>);

impl std::ops::Deref for Locked {
    type Target = Cache;
    fn deref(&self) -> &Cache {
        self.0.as_ref().expect("made by cache()")
    }
}
impl std::ops::DerefMut for Locked {
    fn deref_mut(&mut self) -> &mut Cache {
        self.0.as_mut().expect("made by cache()")
    }
}

fn cache() -> Locked {
    let mut guard = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    guard.get_or_insert_default();
    Locked(guard)
}

fn key(name: &str) -> Key {
    (name.len(), name.into())
}

/// `get_variable_alias`: the old name of a variable, or the new one of an old name. Both are kept.
fn get_variable_alias(var: &SysVar) -> Option<&'static str> {
    var.alias_of.or_else(|| {
        let alias = all_definitions().iter().find(|v| v.alias_of == Some(var.name));
        alias.map(|v| v.name)
    })
}

impl Cache {
    fn is_empty(&self) -> bool {
        self.sections.iter().all(BTreeMap::is_empty)
    }

    /// `write_persist_file_v2`
    fn to_json(&self) -> String {
        let mut out = String::from("{\"Version\": 2");
        for (name, section) in SECTIONS.iter().zip(&self.sections).filter(|(_, s)| !s.is_empty()) {
            let vars = section.iter().map(|((_, name), v)| {
                format!(
                    "{}: {{\"Value\": {}, \"Metadata\": {{\"Host\": {}, \"User\": {}, \"Timestamp\": {}}}}}",
                    quote(name),
                    quote(&v.value),
                    quote(&v.host),
                    quote(&v.user),
                    v.timestamp
                )
            });
            out += &format!(", \"{name}\": {{{}}}", vars.collect::<Vec<_>>().join(", "));
        }
        out.push('}');
        out
    }

    /// `flush_to_file`: a copy is written first, so that one of the two is always whole.
    fn flush_to_file(&self) {
        let backup = format!("{}.backup", self.filename);
        let written = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o640)
            .open(&backup)
            .and_then(|mut f| {
                f.write_all(self.to_json().as_bytes())?;
                f.sync_all()
            });
        if let Err(e) = written.and_then(|()| fs::rename(&backup, &self.filename)) {
            let text = error_log::my_strerror(&e);
            log_err!(
                ERROR_LEVEL,
                EE_CANTCREATEFILE,
                &backup,
                e.raw_os_error().unwrap_or(0),
                &text
            );
        }
    }

    /// The words that set the variables of these parts, the oldest first.
    fn words(&self, sections: [usize; 2]) -> Vec<Vec<u8>> {
        if !self.load {
            return Vec::new();
        }
        let mut vars: Vec<_> = sections.iter().flat_map(|&s| &self.sections[s]).collect();
        vars.sort_by_key(|(_, v)| v.timestamp);
        let word = |(k, v): (&Key, &PersistVar)| format!("--loose_{}={}", k.1, v.value).into_bytes();
        vars.into_iter().map(word).collect()
    }

    fn remove(&mut self, name: &str) {
        for section in &mut self.sections {
            section.remove(&key(name));
        }
    }

    /// `load_aliases`: a file of an older version has one of the two names only.
    fn load_aliases(&mut self) {
        for section in [STATIC, DYNAMIC, STATIC_SENSITIVE, DYNAMIC_SENSITIVE] {
            for ((_, name), v) in self.sections[section].clone() {
                let Some(var) = find_sys_var(name.as_bytes()) else {
                    continue;
                };
                if let Some(alias) = get_variable_alias(var)
                    && !self.sections[section].contains_key(&key(alias))
                {
                    self.sections[section].insert(key(alias), v);
                    if var.alias_of.is_some() {
                        log_err!(WARNING_LEVEL, ER_DEPRECATED_PERSISTED_VARIABLE_WITH_ALIAS, &name, alias);
                    }
                }
            }
        }
        // handle_option_type_change
        if let Some(v) = self.sections[DYNAMIC].remove(&key("ssl_fips_mode")) {
            self.sections[STATIC_EARLY].insert(key("ssl_fips_mode"), v);
        }
    }
}

/// `Json_string` as text.
fn quote(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' => out += "\\\"",
            '\\' => out += "\\\\",
            '\u{8}' => out += "\\b",
            '\u{c}' => out += "\\f",
            '\n' => out += "\\n",
            '\r' => out += "\\r",
            '\t' => out += "\\t",
            c if c < ' ' => out += &format!("\\u{:04x}", c as u32),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// What the file can hold.
#[derive(Debug, PartialEq)]
enum Json {
    Object(Vec<(String, Json)>),
    Text(String),
    Int(i128),
    Other,
}

impl Json {
    fn get(&self, name: &str) -> Option<&Json> {
        match self {
            Json::Object(members) => members.iter().rev().find(|m| m.0 == name).map(|m| &m.1),
            _ => None,
        }
    }

    fn text(&self, name: &str) -> Option<String> {
        match self.get(name) {
            Some(Json::Text(t)) => Some(t.clone()),
            _ => None,
        }
    }
}

struct JsonReader<'a> {
    left: &'a str,
}

impl JsonReader<'_> {
    fn take(&mut self, c: char) -> Option<()> {
        self.left = self.left.trim_start().strip_prefix(c)?;
        Some(())
    }

    fn string(&mut self) -> Option<String> {
        self.take('"')?;
        let mut out = String::new();
        let mut chars = self.left.char_indices();
        while let Some((i, c)) = chars.next() {
            match c {
                '"' => {
                    self.left = &self.left[i + 1..];
                    return Some(out);
                }
                '\\' => match chars.next()?.1 {
                    'b' => out.push('\u{8}'),
                    'f' => out.push('\u{c}'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    'u' => {
                        let mut unit = || {
                            let digits: String = (0..4).filter_map(|_| chars.next().map(|c| c.1)).collect();
                            u16::from_str_radix(&digits, 16).ok()
                        };
                        let first = unit()?;
                        let mut units = vec![first];
                        if (0xD800..0xDC00).contains(&first) {
                            let rest = chars.next()?.1 == '\\' && chars.next()?.1 == 'u';
                            let digits: String = (0..4).filter_map(|_| chars.next().map(|c| c.1)).collect();
                            units.push(u16::from_str_radix(&digits, 16).ok().filter(|_| rest)?);
                        }
                        out += &String::from_utf16(&units).ok()?;
                    }
                    c @ ('"' | '\\' | '/') => out.push(c),
                    _ => return None,
                },
                c if c < ' ' => return None,
                c => out.push(c),
            }
        }
        None
    }

    fn value(&mut self, depth: u32) -> Option<Json> {
        self.left = self.left.trim_start();
        match self.left.chars().next()? {
            '{' if depth < 100 => {
                self.take('{')?;
                let mut members = Vec::new();
                if self.take('}').is_some() {
                    return Some(Json::Object(members));
                }
                loop {
                    let name = self.string()?;
                    self.take(':')?;
                    members.push((name, self.value(depth + 1)?));
                    if self.take(',').is_none() {
                        self.take('}')?;
                        return Some(Json::Object(members));
                    }
                }
            }
            '[' if depth < 100 => {
                self.take('[')?;
                while self.take(']').is_none() {
                    self.value(depth + 1)?;
                    let _ = self.take(',');
                }
                Some(Json::Other)
            }
            '"' => self.string().map(Json::Text),
            _ => {
                let end = self
                    .left
                    .find([',', '}', ']', ' ', '\n', '\r', '\t'])
                    .unwrap_or(self.left.len());
                let word = &self.left[..end];
                self.left = &self.left[end..];
                match word {
                    "true" | "false" | "null" => Some(Json::Other),
                    _ => match word.parse() {
                        Ok(n) => Some(Json::Int(n)),
                        Err(_) => word.parse::<f64>().ok().map(|_| Json::Other),
                    },
                }
            }
        }
    }
}

fn parse_json(text: &str) -> Option<Json> {
    let mut reader = JsonReader { left: text };
    let json = reader.value(0)?;
    reader.left.trim().is_empty().then_some(json)
}

fn corrupted(what: &str) {
    log_err!(ERROR_LEVEL, ER_PERSIST_OPTION_STATUS, what);
}

/// `read_persist_file_v2`: the parts of the file, or `None` when it is of another shape, which has been told.
fn read_sections(json: &Json) -> Option<[BTreeMap<Key, PersistVar>; 6]> {
    match json.get("Version") {
        None => {
            corrupted("Persisted config file corrupted.");
            return None;
        }
        // Version 1 is written by no server that could have written these data.
        Some(Json::Int(2)) => {}
        Some(_) => {
            corrupted("Persisted config file version invalid.");
            return None;
        }
    }
    let mut sections: [BTreeMap<Key, PersistVar>; 6] = Default::default();
    for (name, section) in SECTIONS.iter().zip(&mut sections) {
        let Some(vars) = json.get(name) else { continue };
        let Json::Object(vars) = vars else {
            log_err!(ERROR_LEVEL, ER_JSON_PARSE_ERROR);
            return None;
        };
        for (name, var) in vars {
            let read = || {
                let metadata = var.get("Metadata")?;
                let Some(Json::Int(timestamp)) = metadata.get("Timestamp") else {
                    return None;
                };
                Some(PersistVar {
                    value: var.text("Value")?,
                    timestamp: u64::try_from(*timestamp).ok()?,
                    user: metadata.text("User")?,
                    host: metadata.text("Host")?,
                })
            };
            let Some(var) = read() else {
                log_err!(ERROR_LEVEL, ER_JSON_PARSE_ERROR);
                return None;
            };
            section.insert(key(name), var);
        }
    }
    Some(sections)
}

/// `Persisted_variables_cache::init` and `load_persist_file`: reads `filename`, which need not be there. With `load` off
/// its variables are kept, but not set. The error has been told.
pub fn load_persist_file(filename: &str, load: bool) -> Result<(), Logged> {
    let mut cache = cache();
    cache.filename = filename.into();
    cache.load = load;
    if !load {
        return Ok(());
    }
    let backup = format!("{filename}.backup");
    let read = |name: &str| fs::read_to_string(name).ok().map(|t| parse_json(&t));
    // A whole backup is newer than the file.
    let json = match read(&backup) {
        Some(Some(json)) => {
            let _ = fs::rename(&backup, filename);
            json
        }
        other => {
            if other.is_some() {
                let _ = fs::remove_file(&backup);
            }
            match read(filename) {
                None => return Ok(()),
                Some(Some(json)) => json,
                Some(None) => {
                    log_err!(ERROR_LEVEL, ER_JSON_PARSE_ERROR);
                    return Err(Logged);
                }
            }
        }
    };
    cache.sections = read_sections(&json).ok_or(Logged)?;
    cache.load_aliases();
    Ok(())
}

/// `append_parse_early_variables`: what goes behind the words of the command line, and wins over them.
pub fn parse_early_words() -> Vec<Vec<u8>> {
    cache().words([STATIC_EARLY, DYNAMIC_EARLY])
}

/// `append_read_only_variables`
pub fn read_only_words() -> Vec<Vec<u8>> {
    cache().words([STATIC, STATIC_SENSITIVE])
}

/// The value that an assignment gets from the text in the file.
fn value_from_text(var: &SysVar, text: &str) -> SetValue {
    match var.kind {
        Kind::Int(..) | Kind::Long(..) | Kind::Longlong(..) => {
            text.parse().map_or(SetValue::Str(text.into()), SetValue::Int)
        }
        Kind::Uint(..) | Kind::Ulong(..) | Kind::Ulonglong(..) => {
            text.parse().map_or(SetValue::Str(text.into()), SetValue::Uint)
        }
        Kind::Double(..) => text.parse().map_or(SetValue::Str(text.into()), SetValue::Real),
        _ => SetValue::Str(text.into()),
    }
}

fn mark_persisted(var: &'static SysVar, filename: &str, v: &PersistVar) {
    var.change_state(|state| {
        state.source = VariableSource::Persisted;
        state.path = filename.into();
        state.timestamp = v.timestamp;
        state.user = v.user.clone().into();
        state.host = v.host.clone().into();
    });
}

/// `set_persisted_options`: sets the dynamic variables, with a session that may, before the first client comes. What is
/// wrong with one of them is told in the error log, and ends it.
pub fn set_persisted_options(thd: &mut Thd) {
    set_options(thd, None);
}

/// The same for the variables of a component or plugin that has just come
pub fn set_persisted_options_of(thd: &mut Thd, owner: &str) {
    set_options(thd, Some(owner));
}

fn set_options(thd: &mut Thd, owner: Option<&str>) {
    let (vars, early, filename) = {
        let cache = cache();
        if !cache.load {
            return;
        }
        let of = |sections: &[usize]| {
            let mut vars: Vec<(String, PersistVar)> = Vec::new();
            for &s in sections {
                vars.extend(cache.sections[s].iter().map(|(k, v)| (k.1.clone(), v.clone())));
            }
            vars.sort_by_key(|v| v.1.timestamp);
            vars
        };
        let early = of(&[STATIC, STATIC_SENSITIVE, STATIC_EARLY, DYNAMIC_EARLY]);
        (of(&[DYNAMIC, DYNAMIC_SENSITIVE]), early, cache.filename.clone())
    };
    for (name, v) in &vars {
        let var = find_sys_var(name.as_bytes());
        if owner.is_some_and(|owner| var.is_none_or(|var| var.props.plugin != owner)) {
            continue;
        }
        let Some(var) = var else {
            // It waits for its component.
            if find_definition(name).is_some_and(|var| !var.props.plugin.is_empty()) {
                continue;
            }
            log_err!(WARNING_LEVEL, ER_UNKNOWN_VARIABLE_IN_PERSISTED_CONFIG_FILE, name);
            continue;
        };
        // An old name has been set by the new one.
        if var.alias_of.is_none() {
            let value = value_from_text(var, &v.value);
            if set_variable(thd, VarType::Global, name.as_bytes(), value).is_err() {
                let text = thd.da().error().map(|e| e.message_text.clone()).unwrap_or_default();
                log_err!(ERROR_LEVEL, ER_PERSIST_OPTION_STATUS, &text);
                break;
            }
        }
        mark_persisted(var, &filename, v);
    }
    // set_parse_early_sources
    for (name, v) in &early {
        if let Some(var) = find_sys_var(name.as_bytes()) {
            mark_persisted(var, &filename, v);
        }
    }
    for warning in thd.da().conditions.iter().filter(|c| c.severity == Severity::Warning) {
        if warning.mysql_errno == ER_WARN_DEPRECATED_SYNTAX {
            error_log::log_text(
                WARNING_LEVEL,
                ER_SERVER_WARN_DEPRECATED,
                "Server",
                warning.message_text.clone(),
            );
        } else {
            log_err!(
                WARNING_LEVEL,
                ER_ERROR_INFO_FROM_DA,
                warning.mysql_errno,
                &warning.message_text
            );
        }
    }
}

/// `Persisted_variables_cache::set_variable`, then `flush_to_file`: SET PERSIST and SET PERSIST_ONLY, after the variable
/// itself has its value.
pub fn persist_variable(thd: &mut Thd, set: &SetVar) -> Result<(), Reported> {
    let var = set.var;
    let only = set.var_type == VarType::PersistOnly;
    let is_bool = matches!(var.kind, Kind::Bool() | Kind::Bit(..));
    let mut value = match only {
        false => String::from_utf8_lossy(&var.to_text(var.global_value(thd))).into_owned(),
        true if set.value == SetValue::Default => {
            String::from_utf8_lossy(&var.to_text(var.compiled_default())).into_owned()
        }
        true if set.value == SetValue::Null => String::new(),
        true => String::from_utf8_lossy(&set.value_text()).into_owned(),
    };
    if only && is_bool {
        // check_boolean_value
        let on = ["ON", "TRUE", "1"].iter().any(|n| n.eq_ignore_ascii_case(&value));
        let off = ["OFF", "FALSE", "0"].iter().any(|n| n.eq_ignore_ascii_case(&value));
        if !(on || off) {
            return Err(set.wrong_value(thd, value.as_bytes()));
        }
        value = if on { "ON" } else { "OFF" }.into();
    }
    if var.is_sensitive() {
        if !GLOBAL.persist_sensitive_variables_in_plaintext.get() {
            return Err(thd.my_error(ER_CANNOT_PERSIST_SENSITIVE_VARIABLES, &[var.name.into()]));
        }
        let code = ER_WARN_CANNOT_SECURELY_PERSIST_SENSITIVE_VARIABLES;
        thd.push_warning(Severity::Warning, code, &[var.name.into()]);
    }
    let is_static = only && var.is_readonly() || var.is_persist_readonly();
    let section = match (var.is_parse_early(), var.is_sensitive(), is_static) {
        (true, _, true) => STATIC_EARLY,
        (true, _, false) => DYNAMIC_EARLY,
        (false, true, true) => STATIC_SENSITIVE,
        (false, true, false) => DYNAMIC_SENSITIVE,
        (false, false, true) => STATIC,
        (false, false, false) => DYNAMIC,
    };
    let entry = PersistVar {
        value,
        timestamp: thd.start_utime,
        user: String::from_utf8_lossy(&thd.security_ctx.user).into_owned(),
        host: String::from_utf8_lossy(&thd.security_ctx.host).into_owned(),
    };
    let mut cache = cache();
    for name in [Some(var.name), get_variable_alias(var)].into_iter().flatten() {
        cache.remove(name);
        cache.sections[section].insert(key(name), entry.clone());
    }
    cache.flush_to_file();
    Ok(())
}

/// `reset_persisted_variables`: RESET PERSIST, of one variable or of all.
pub fn reset_persisted_variables(thd: &mut Thd, name: Option<&str>, if_exists: bool) -> Result<(), Reported> {
    let found: [bool; 6] = {
        let cache = cache();
        let names = name.map(|n| {
            (
                n.to_ascii_lowercase(),
                find_sys_var(n.as_bytes()).and_then(get_variable_alias),
            )
        });
        cache.sections.each_ref().map(|section| match &names {
            None => !section.is_empty(),
            Some((n, alias)) => section.contains_key(&key(n)) || alias.is_some_and(|a| section.contains_key(&key(a))),
        })
    };
    if found[DYNAMIC] || found[DYNAMIC_SENSITIVE] || found[DYNAMIC_EARLY] {
        check_priv(thd, false)?;
    }
    if found[STATIC] || found[STATIC_SENSITIVE] || found[STATIC_EARLY] {
        check_priv(thd, true)?;
    }
    if !found.contains(&true) {
        return match name {
            Some(name) if if_exists => {
                thd.push_warning(Severity::Warning, ER_VAR_DOES_NOT_EXIST, &[name.into()]);
                Ok(())
            }
            Some(name) => Err(thd.my_error(ER_VAR_DOES_NOT_EXIST, &[name.into()])),
            None => Ok(()),
        };
    }
    let mut cache = cache();
    match name {
        None => cache.sections = Default::default(),
        Some(name) => {
            let alias = find_sys_var(name.as_bytes()).and_then(get_variable_alias);
            cache.remove(&name.to_ascii_lowercase());
            if let Some(alias) = alias {
                cache.remove(alias);
            }
        }
    }
    debug_assert!(name.is_some() || cache.is_empty());
    cache.flush_to_file();
    Ok(())
}

/// `performance_schema.persisted_variables`
pub fn persisted_variables() -> Vec<(String, PersistVar)> {
    let cache = cache();
    let order = [
        DYNAMIC,
        DYNAMIC_EARLY,
        DYNAMIC_SENSITIVE,
        STATIC,
        STATIC_EARLY,
        STATIC_SENSITIVE,
    ];
    let vars = order.iter().flat_map(|&s| &cache.sections[s]);
    vars.map(|(k, v)| (k.1.clone(), v.clone())).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_file_is_mysqls() {
        // Written by MySQL 9.7.4.
        let real = concat!(
            r#"{"Version": 2, "mysql_static_variables": {"back_log": {"Value": "99", "Metadata": {"Host": "localhost", "#,
            r#""User": "root", "Timestamp": 1798738545614084}}}, "mysql_dynamic_variables": {"init_connect": {"Value": "#,
            r#""set @a=\"x\"", "Metadata": {"Host": "localhost", "User": "root", "Timestamp": 1798738526919073}}}, "#,
            r#""mysql_dynamic_parse_early_variables": {"max_connections": {"Value": "77", "Metadata": {"Host": "#,
            r#""localhost", "User": "root", "Timestamp": 1798738545612039}}}}"#
        );
        let sections = read_sections(&parse_json(real).unwrap()).unwrap();
        assert_eq!(sections[DYNAMIC][&key("init_connect")].value, "set @a=\"x\"");
        let cache = Cache {
            sections,
            filename: String::new(),
            load: true,
        };
        assert_eq!(cache.to_json(), real);
        assert_eq!(
            cache.words([STATIC_EARLY, DYNAMIC_EARLY]),
            [b"--loose_max_connections=77"]
        );
        for broken in [r#"{"Version": 2, "mysql_dynamic_vari"#, "{} x", r#"{"a" 1}"#, ""] {
            assert_eq!(parse_json(broken), None, "{broken}");
        }
    }
}
