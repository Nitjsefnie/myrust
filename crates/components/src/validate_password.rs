// Copyright (c) 2017, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, components/validate_password/validate_password_imp.cc, plugin/password_validation/validate_password.cc.

//! What a password must have. The component and the older plugin are two installations of the same: each has its variables.

use crate::{Component, Parts};
use error_log::{WARNING_LEVEL, log_message, log_plugin_message};
use errors::*;
use mysys::my_systime::localtime_r;
use parking_lot::RwLock;
use perfschema::{Row, StateTable, Value as Cell, text};
use session::services::{PASSWORD_VALIDATION, PasswordValidation};
use session::set_var::{SetVar, VarType};
use session::sys_vars::ArgType::ReqArg;
use session::sys_vars::{CellBool, CellI32, CellStr, CellU64, Names, P, Value};
use session::sys_vars_hooks::register_update;
use session::system_variables::is_installed;
use session::{Reported, Severity, Str, Thd, loadable_variables};
use std::collections::BTreeSet;
use std::io::BufRead;
use std::time::{SystemTime, UNIX_EPOCH};
use strings::{CharsetInfo, my_charset_utf8mb3_general_ci};

const MAX_DICTIONARY_FILE_LENGTH: u64 = 1024 * 1024;
const PASSWORD_SCORE: u32 = 25;
const MIN_DICTIONARY_WORD_LENGTH: usize = 4;
static POLICY_NAMES: Names = &["LOW", "MEDIUM", "STRONG"];
const LOW: u64 = 0;
const MEDIUM: u64 = 1;
const STRONG: u64 = 2;

loadable_variables! {
    ComponentVariables, COMPONENT_VARIABLES, COMPONENT_DEFINITIONS, "component_validate_password", "validate_password.";
    length: Int(0, 0, 1) = 8, P.cmd(ReqArg).update("validate_password::length_update"),
        "Password validate length to check for minimum password_length";
    number_count: Int(0, 0, 1) = 1, P.cmd(ReqArg).update("validate_password::length_update"),
        "password validate digit to ensure minimum numeric character in password";
    mixed_case_count: Int(0, 0, 1) = 1, P.cmd(ReqArg).update("validate_password::length_update"),
        "Password validate mixed case to ensure minimum upper/lower case in password";
    special_char_count: Int(0, 0, 1) = 1, P.cmd(ReqArg).update("validate_password::length_update"),
        "password validate special to ensure minimum special character in password";
    policy: Enum(POLICY_NAMES) = MEDIUM, P.cmd(ReqArg),
        "password_validate_policy choosen policy to validate password possible values are LOW MEDIUM (default), STRONG";
    dictionary_file: Str() = None, P.cmd(ReqArg).update("validate_password::dictionary_update"),
        "password_validate_dictionary file to be loaded and check for password";
    check_user_name: Bool() = true, P.cmd(ReqArg),
        "Check if the password matches the login or the effective user names or the reverse of them";
    changed_characters_percentage: Int(0, 100, 1) = 0, P.cmd(ReqArg).update("validate_password::length_update"),
        "password validate percentage of changed characters required in new password. Valid values between 0 and 100.";
}

loadable_variables! {
    PluginVariables, PLUGIN_VARIABLES, PLUGIN_DEFINITIONS, "validate_password", "validate_password_";
    length: Int(0, 0, 1) = 8, P.cmd(ReqArg).update("validate_password::length_update"),
        "Password validate length to check for minimum password_length";
    number_count: Int(0, 0, 1) = 1, P.cmd(ReqArg).update("validate_password::length_update"),
        "password validate digit to ensure minimum numeric character in password";
    mixed_case_count: Int(0, 0, 1) = 1, P.cmd(ReqArg).update("validate_password::length_update"),
        "Password validate mixed case to ensure minimum upper/lower case in password";
    special_char_count: Int(0, 0, 1) = 1, P.cmd(ReqArg).update("validate_password::length_update"),
        "password validate special to ensure minimum special character in password";
    policy: Enum(POLICY_NAMES) = MEDIUM, P.cmd(ReqArg),
        "password_validate_policy choosen policy to validate password possible values are LOW MEDIUM (default), STRONG";
    dictionary_file: Str() = None, P.cmd(ReqArg).update("validate_password::dictionary_update"),
        "password_validate_dictionary file to be loaded and check for password";
    check_user_name: Bool() = true, P.cmd(ReqArg),
        "Check if the password matches the login or the effective user names or the reverse of them";
}

/// One of the two: its variables and its dictionary
struct Installation {
    length: &'static CellI32,
    number_count: &'static CellI32,
    mixed_case_count: &'static CellI32,
    special_char_count: &'static CellI32,
    changed_characters_percentage: Option<&'static CellI32>,
    check_user_name: &'static CellBool,
    policy: &'static CellU64,
    dictionary_file: &'static CellStr,
    dictionary: RwLock<Dictionary>,
    is_plugin: bool,
}

/// The locks of `rwlock_instances`, as long as their owner is installed
fn rwlock_instances() -> Vec<Row> {
    let owners = [
        (&COMPONENT.parts, &OF_COMPONENT.dictionary),
        (&PLUGIN, &OF_PLUGIN.dictionary),
    ];
    let there = owners.into_iter().filter(|(parts, _)| is_installed(parts.owner));
    there
        .map(|(parts, lock)| {
            let address = std::ptr::from_ref(lock).addr() as u64;
            vec![
                text(parts.instruments[0]),
                Cell::Uint(address),
                Cell::Null,
                Cell::Int(0),
            ]
        })
        .collect()
}

struct Dictionary {
    words: BTreeSet<Vec<u8>>,
    last_parsed: String,
}

static OF_COMPONENT: Installation = Installation {
    length: &COMPONENT_VARIABLES.length,
    number_count: &COMPONENT_VARIABLES.number_count,
    mixed_case_count: &COMPONENT_VARIABLES.mixed_case_count,
    special_char_count: &COMPONENT_VARIABLES.special_char_count,
    changed_characters_percentage: Some(&COMPONENT_VARIABLES.changed_characters_percentage),
    check_user_name: &COMPONENT_VARIABLES.check_user_name,
    policy: &COMPONENT_VARIABLES.policy,
    dictionary_file: &COMPONENT_VARIABLES.dictionary_file,
    dictionary: RwLock::new(Dictionary::NONE),
    is_plugin: false,
};

static OF_PLUGIN: Installation = Installation {
    length: &PLUGIN_VARIABLES.length,
    number_count: &PLUGIN_VARIABLES.number_count,
    mixed_case_count: &PLUGIN_VARIABLES.mixed_case_count,
    special_char_count: &PLUGIN_VARIABLES.special_char_count,
    changed_characters_percentage: None,
    check_user_name: &PLUGIN_VARIABLES.check_user_name,
    policy: &PLUGIN_VARIABLES.policy,
    dictionary_file: &PLUGIN_VARIABLES.dictionary_file,
    dictionary: RwLock::new(Dictionary::NONE),
    is_plugin: true,
};

pub static COMPONENT: Component = Component {
    file: "component_validate_password",
    name: "mysql:validate_password",
    provides: &[
        "validate_password.validate_password",
        "validate_password_changed_characters.validate_password",
    ],
    requires: &[],
    registration_failed: ER_VALIDATE_PWD_VARIABLE_REGISTRATION_FAILED,
    parts: Parts {
        owner: "component_validate_password",
        system_variables: COMPONENT_DEFINITIONS,
        status_variables: &[
            ("validate_password.dictionary_file_last_parsed", || {
                OF_COMPONENT.last_parsed()
            }),
            ("validate_password.dictionary_file_words_count", || {
                OF_COMPONENT.words_count()
            }),
        ],
        instruments: &["wait/synch/rwlock/validate_pwd/LOCK_dict_file"],
        init: |_| {
            OF_COMPONENT.init();
            PASSWORD_VALIDATION.register(
                "component_validate_password",
                PasswordValidation {
                    validate: |thd, password| OF_COMPONENT.policy_strength(thd, password, OF_COMPONENT.policy.get()),
                    get_strength: |thd, password| OF_COMPONENT.strength(thd, password),
                    changed_characters: Some(|current, new| OF_COMPONENT.changed_characters(current, new)),
                },
            );
            Ok(())
        },
        deinit: |_| {
            PASSWORD_VALIDATION.unregister("component_validate_password");
            *OF_COMPONENT.dictionary.write() = Dictionary::NONE;
        },
    },
};

pub static PLUGIN: Parts = Parts {
    owner: "validate_password",
    system_variables: PLUGIN_DEFINITIONS,
    status_variables: &[
        ("validate_password_dictionary_file_last_parsed", || {
            OF_PLUGIN.last_parsed()
        }),
        ("validate_password_dictionary_file_words_count", || {
            OF_PLUGIN.words_count()
        }),
    ],
    instruments: &["wait/synch/rwlock/validate/LOCK_dict_file"],
    init: |thd| {
        warn_of_plugin(thd);
        OF_PLUGIN.init();
        PASSWORD_VALIDATION.register(
            "validate_password",
            PasswordValidation {
                validate: |thd, password| OF_PLUGIN.policy_strength(thd, password, OF_PLUGIN.policy.get()),
                get_strength: |thd, password| OF_PLUGIN.strength(thd, password),
                changed_characters: None,
            },
        );
        Ok(())
    },
    deinit: |thd| {
        warn_of_plugin(thd);
        PASSWORD_VALIDATION.unregister("validate_password");
        *OF_PLUGIN.dictionary.write() = Dictionary::NONE;
    },
};

fn warn_of_plugin(thd: &mut Thd) {
    let args = ["validate password plugin".into(), "validate_password component".into()];
    thd.push_warning(Severity::Warning, ER_WARN_DEPRECATED_SYNTAX, &args);
}

fn of(set: &SetVar) -> &'static Installation {
    match set.var.name.starts_with("validate_password.") {
        true => &OF_COMPONENT,
        false => &OF_PLUGIN,
    }
}

fn dictionary_update(_: &mut Thd, set: &SetVar, _: VarType) -> Result<(), Reported> {
    of(set).read_dictionary_file();
    Ok(())
}

fn length_update(_: &mut Thd, set: &SetVar, _: VarType) -> Result<(), Reported> {
    of(set).readjust_length();
    Ok(())
}

pub(crate) fn init() {
    perfschema::register("rwlock_instances", StateTable::readonly(|_| Ok(rwlock_instances())));
    register_update("validate_password::dictionary_update", dictionary_update);
    register_update("validate_password::length_update", length_update);
}

/// How many characters there are, and how many of them are upper, lower, digits and others
#[derive(Default)]
struct Count {
    chars: i32,
    upper: i32,
    lower: i32,
    digit: i32,
    special: i32,
}

/// The characters of a text with the code of each
fn characters(cs: &'static CharsetInfo, text: &[u8]) -> Vec<u32> {
    let mut rest = text;
    std::iter::from_fn(|| {
        if rest.is_empty() {
            return None;
        }
        let length = cs.mb_ctype(rest).0;
        let (is_known, wc) = cs.mb_wc(rest);
        rest = rest.get(length.unsigned_abs().max(1) as usize..)?;
        Some(if is_known > 0 { wc } else { 0 })
    })
    .collect()
}

fn lower(text: &[u8]) -> Vec<u8> {
    let mut out = text.to_vec();
    my_charset_utf8mb3_general_ci.casedn(&mut out);
    out
}

impl Dictionary {
    const NONE: Dictionary = Dictionary {
        words: BTreeSet::new(),
        last_parsed: String::new(),
    };
}

impl Installation {
    fn init(&self) {
        self.read_dictionary_file();
        self.readjust_length();
    }

    /// A warning in the log: the two have some messages of their own.
    fn warn(&self, of_component: u32, of_plugin: u32, args: &[Arg]) {
        match self.is_plugin {
            true => log_plugin_message(WARNING_LEVEL, of_plugin, "validate_password", args),
            false => log_message(WARNING_LEVEL, of_component, "Server", args),
        }
    }

    fn last_parsed(&self) -> Value {
        Value::Str(Str::from(self.dictionary.read().last_parsed.as_bytes()))
    }

    fn words_count(&self) -> Value {
        Value::Uint(self.dictionary.read().words.len() as u64)
    }

    /// `dictionary_activate`
    fn activate(&self, words: BTreeSet<Vec<u8>>) {
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        let tm = localtime_r(now.map_or(0, |d| d.as_secs() as i64));
        let (year, month) = (tm.year + 1900, tm.mon + 1);
        let last_parsed = format!(
            "{year:04}-{month:02}-{:02} {:02}:{:02}:{:02}",
            tm.mday, tm.hour, tm.min, tm.sec
        );
        *self.dictionary.write() = Dictionary { words, last_parsed };
    }

    /// `read_dictionary_file`. A line without its end is no word.
    fn read_dictionary_file(&self) {
        let Some(file) = self.dictionary_file.get() else {
            if self.policy.get() == STRONG {
                let of_component = ER_VALIDATE_PWD_STRONG_POLICY_DICT_FILE_UNSPECIFIED;
                self.warn(of_component, ER_VALIDATE_PWD_DICT_FILE_NOT_SPECIFIED, &[]);
            }
            return self.activate(BTreeSet::new());
        };
        let path = String::from_utf8_lossy(&file).into_owned();
        let Ok(file) = std::fs::File::open(path) else {
            let of_component = ER_VALIDATE_PWD_DICT_FILE_OPEN_FAILED;
            self.warn(of_component, ER_VALIDATE_PWD_DICT_FILE_NOT_LOADED, &[]);
            return;
        };
        if file.metadata().is_ok_and(|m| m.len() > MAX_DICTIONARY_FILE_LENGTH) {
            let code = ER_VALIDATE_PWD_DICT_FILE_TOO_BIG;
            self.warn(code, code, &[]);
            return;
        }
        let mut words = BTreeSet::new();
        let mut reader = std::io::BufReader::new(file);
        let mut line = Vec::new();
        while reader.read_until(b'\n', &mut line).is_ok_and(|n| n > 0) {
            if line.pop() == Some(b'\n') {
                words.insert(std::mem::take(&mut line));
            }
        }
        self.activate(words);
    }

    /// `validate_dictionary_check`: no part of the password is a word.
    fn dictionary_check(&self, password: &[u8]) -> bool {
        let dictionary = self.dictionary.read();
        if dictionary.words.is_empty() {
            return true;
        }
        let text = lower(password);
        (MIN_DICTIONARY_WORD_LENGTH..=text.len())
            .flat_map(|length| text.windows(length))
            .all(|part| !dictionary.words.contains(part))
    }

    /// `readjust_validate_password_length`
    fn readjust_length(&self) {
        let counts = [
            self.number_count,
            self.mixed_case_count,
            self.mixed_case_count,
            self.special_char_count,
        ];
        let least = counts.iter().fold(0i32, |sum, count| sum.wrapping_add(count.get()));
        if self.length.get() < least {
            let code = ER_VALIDATE_PWD_LENGTH_CHANGED;
            self.warn(code, code, &[least.into()]);
            self.length.set(least);
        }
    }

    /// `is_valid_password_by_user_name`: not the name of who sets it, nor that backwards
    fn is_valid_by_user_name(&self, thd: &Thd, password: &[u8]) -> bool {
        if !self.check_user_name.get() {
            return true;
        }
        let ctx = &thd.security_ctx;
        [&ctx.user, &ctx.priv_user]
            .into_iter()
            .all(|user| user.is_empty() || user != password && !user.iter().rev().eq(password))
    }

    fn count(&self, password: &[u8]) -> Count {
        let cs = my_charset_utf8mb3_general_ci;
        let mut count = Count::default();
        let mut rest = password;
        while !rest.is_empty() {
            let (length, ctype) = cs.mb_ctype(rest);
            // `iterator_get_next`: bytes that are no character count as one.
            let Some(next) = rest.get(length.unsigned_abs().max(1) as usize..) else {
                break;
            };
            rest = next;
            count.chars += 1;
            let of = match () {
                () if ctype & strings::MY_CHAR_L != 0 => &mut count.lower,
                () if ctype & strings::MY_CHAR_U != 0 => &mut count.upper,
                () if ctype & strings::MY_CHAR_NMR != 0 => &mut count.digit,
                () => &mut count.special,
            };
            *of += 1;
        }
        count
    }

    /// `validate_password_policy_strength`
    fn policy_strength(&self, thd: &Thd, password: &[u8], policy: u64) -> bool {
        let count = self.count(password);
        if count.chars < self.length.get() || !self.is_valid_by_user_name(thd, password) {
            return false;
        }
        let has_all = count.upper >= self.mixed_case_count.get()
            && count.lower >= self.mixed_case_count.get()
            && count.special >= self.special_char_count.get()
            && count.digit >= self.number_count.get();
        policy == LOW || has_all && (policy == MEDIUM || self.dictionary_check(password))
    }

    /// `validate_password_imp::get_strength`
    fn strength(&self, thd: &Thd, password: &[u8]) -> Option<u32> {
        if !self.is_valid_by_user_name(thd, password) {
            return None;
        }
        let chars = self.count(password).chars;
        if chars < MIN_DICTIONARY_WORD_LENGTH as i32 {
            return None;
        }
        if chars < self.length.get() {
            return Some(PASSWORD_SCORE);
        }
        let policy = match self.policy_strength(thd, password, MEDIUM) {
            false => LOW,
            true if self.dictionary_check(password) => STRONG,
            true => MEDIUM,
        };
        Some((policy as u32 + 1) * PASSWORD_SCORE + PASSWORD_SCORE)
    }

    /// `validate_password_changed_characters_imp::validate`
    fn changed_characters(&self, current: &[u8], new: &[u8]) -> Result<(), (u32, u32)> {
        let percentage = self.changed_characters_percentage.map_or(0, CellI32::get) as u32;
        if percentage == 0 {
            return Ok(());
        }
        let of = |text: &[u8]| characters(my_charset_utf8mb3_general_ci, &lower(text));
        let (current, new) = (of(current), of(new));
        // Below, a character counts once.
        let wanted = (self.length.get() as u32).max(current.len() as u32) * percentage / 100;
        let (current, new) = (BTreeSet::from_iter(current), BTreeSet::from_iter(new));
        let changed = new.difference(&current).count() as u32;
        if changed < wanted {
            Err((wanted, changed))
        } else {
            Ok(())
        }
    }
}
