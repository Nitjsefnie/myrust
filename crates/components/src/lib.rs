// Copyright (c) 2016, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, components/libminchassis/dynamic_loader.cc, dynamic_loader_scheme_file.cc, sql/server_component/
// dynamic_loader_path_filter.cc.

//! The components and the plugins that MySQL has as shared libraries. Here they are part of the program, and INSTALL only wakes them: what one
//! brings (system and status variables, functions, services) is there from then until UNINSTALL.
//!
//! A crate with a component of its own gives it to [`register`] at the start of the server.

mod connection_control;
pub mod plugins;
mod validate_password;

use error_log::{ERROR_LEVEL, Logged, log_err};
use errors::*;
use parking_lot::RwLock;
use session::status_vars::{LoadableStatus, set_loadable_status};
use session::sys_vars::{SysVar, Value};
use session::system_variables::{VarState, add_loadable, set_installed, variables_of};
use session::{GLOBAL, Reported, Thd};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

/// What INSTALL brings and UNINSTALL takes away: of a component, or of a plugin.
#[derive(Clone, Copy)]
pub struct Parts {
    /// Whose the variables are; the name of the component or plugin
    pub owner: &'static str,
    pub system_variables: &'static [SysVar],
    pub status_variables: &'static [LoadableStatus],
    /// What the performance schema measures of it; the names stay when it goes.
    pub instruments: &'static [&'static str],
    /// With the variables in place. `Err`: it is not installed.
    pub init: fn(&mut Thd) -> Result<(), Reported>,
    pub deinit: fn(&mut Thd),
}

/// `mysql_component_t`
pub struct Component {
    /// The file behind `file://`, without its ending
    pub file: &'static str,
    /// `DECLARE_COMPONENT`: the name in errors
    pub name: &'static str,
    /// The services that it provides, as `service.component`
    pub provides: &'static [&'static str],
    /// The services that it needs and the server does not have
    pub requires: &'static [&'static str],
    /// Its message in the log for a variable whose value is wrong
    pub registration_failed: u32,
    pub parts: Parts,
}

/// What INSTALL COMPONENT … SET gives to variables: their names with `-` between the words, and the values as on the command line.
pub type Given = Vec<(String, Vec<u8>)>;

/// Gives a variable the text of an option.
pub type SetOption = fn(&'static SysVar, &[u8]) -> Result<(), Logged>;

/// From the program, which reads the options
pub static SET_OPTION: OnceLock<SetOption> = OnceLock::new();

static KNOWN: RwLock<Vec<&'static Component>> = RwLock::new(Vec::new());

/// Those that are loaded, in the order in which they were
static LOADED: RwLock<Vec<&'static Component>> = RwLock::new(Vec::new());

/// The state that the variables of an owner had before it was there: what the command line gave them
static STARTED: RwLock<Vec<(&'static str, Vec<(Value, VarState)>)>> = RwLock::new(Vec::new());

/// What was installed is there again. Until then the server has not read the variables of `mysqld-auto.cnf`, and does so for all at once.
pub static SERVER_STARTED: AtomicBool = AtomicBool::new(false);

/// Before the options are read.
pub fn register(component: &'static Component) {
    add_loadable(component.parts.system_variables);
    KNOWN.write().push(component);
}

/// Everything of this crate; before the options are read.
pub fn init() {
    validate_password::init();
    connection_control::init();
    register(&validate_password::COMPONENT);
    register(&connection_control::COMPONENT);
    plugins::init();
}

/// Puts the parts in place. A variable takes what it was given out of `given`.
fn start(thd: &mut Thd, parts: &Parts, given: &mut Given) -> Result<(), StartError> {
    let state = variables_of(parts.owner)
        .map(|v| (v.stored_global_value(), v.state()))
        .collect();
    STARTED.write().push((parts.owner, state));
    set_installed(parts.owner, true);
    psi::classes().register(parts.instruments);
    set_loadable_status(parts.owner, parts.status_variables);
    if SERVER_STARTED.load(Relaxed) {
        session::persisted_variable::set_persisted_options_of(thd, parts.owner);
    }
    let started = give(parts, given)
        .map_err(StartError::Variable)
        .and_then(|()| (parts.init)(thd).map_err(StartError::Init));
    if started.is_err() {
        forget(parts);
    }
    started
}

enum StartError {
    /// Its variable has a wrong value: told in the log.
    Variable(&'static str),
    Init(Reported),
}

/// `register_variable`: values of the statement go before those of the command line and of `mysqld-auto.cnf`.
fn give(parts: &Parts, given: &mut Given) -> Result<(), &'static str> {
    for var in variables_of(parts.owner) {
        let option = var.name.replace('_', "-");
        let mut is_set = Ok(());
        given.retain(|(name, text)| {
            let is_its = *name == option;
            if is_its && is_set.is_ok() {
                is_set = SET_OPTION.get().map_or(Ok(()), |set| set(var, text));
            }
            !is_its
        });
        if is_set.is_err() {
            let name = var.name.rsplit('.').next().unwrap_or(var.name);
            log_err!(ERROR_LEVEL, ER_SYS_VAR_COMPONENT_FAILED_TO_PARSE_VARIABLE_OPTIONS, name);
            return Err(var.name);
        }
    }
    Ok(())
}

/// Takes the parts away.
pub(crate) fn stop(thd: &mut Thd, parts: &Parts) {
    (parts.deinit)(thd);
    forget(parts);
}

fn forget(parts: &Parts) {
    set_loadable_status(parts.owner, &[]);
    set_installed(parts.owner, false);
    let mut started = STARTED.write();
    if let Some(at) = started.iter().position(|(owner, _)| *owner == parts.owner) {
        for (var, (value, state)) in variables_of(parts.owner).zip(started.remove(at).1) {
            var.store_global(&value);
            var.change_state(|now| *now = state);
        }
    }
}

/// `check_valid_path`, and no more than `NAME_CHAR_LEN` characters
fn is_file_name(file: &str) -> bool {
    !file.contains('/') && file.chars().count() <= 64
}

/// `dlopen` that fails. MySQL tells the number that its loader has left behind.
pub(crate) fn cannot_open(thd: &mut Thd, file: &str) -> Reported {
    let dir = GLOBAL.plugin_dir.get();
    let path = format!(
        "{}/{file}",
        String::from_utf8_lossy(dir.as_deref().unwrap_or_default()).trim_end_matches('/')
    );
    let text = match std::path::Path::new(&path).is_dir() {
        true => format!("{path}: cannot read file data: Is a directory"),
        false => format!("{path}: cannot open shared object file: No such file or directory"),
    };
    thd.my_error(ER_CANT_OPEN_LIBRARY, &[(&path).into(), 11.into(), (&text).into()])
}

/// The component in a file, loaded or not.
pub fn find(file: &str) -> Option<&'static Component> {
    KNOWN.read().iter().copied().find(|c| c.file == file)
}

/// `load_component_by_urn`: the component that a URN names, if it is not loaded.
fn component_of(thd: &mut Thd, urn: &str) -> Result<&'static Component, Reported> {
    let Some((scheme, file)) = urn.split_once("://") else {
        return Err(thd.my_error(ER_COMPONENTS_NO_SCHEME, &[urn.into()]));
    };
    if scheme != "file" {
        return Err(thd.my_error(ER_COMPONENTS_NO_SCHEME_SERVICE, &[scheme.into(), urn.into()]));
    }
    if is_file_name(file) {
        match find(file) {
            None => {
                let _ = cannot_open(thd, &format!("{file}.so"));
            }
            Some(component) if !is_loaded(component) => return Ok(component),
            Some(_) => {}
        }
    }
    Err(thd.my_error(ER_COMPONENTS_CANT_LOAD, &[urn.into()]))
}

fn is_loaded(component: &Component) -> bool {
    LOADED.read().iter().any(|c| std::ptr::eq(*c, component))
}

/// The components of a group that can be loaded together.
pub fn group_of(thd: &mut Thd, urns: &[String]) -> Result<Vec<&'static Component>, Reported> {
    let mut group: Vec<&'static Component> = Vec::new();
    for urn in urns {
        let component = component_of(thd, urn)?;
        if group.iter().any(|c| std::ptr::eq(*c, component)) {
            return Err(thd.my_error(ER_COMPONENTS_CANT_LOAD, &[urn.into()]));
        }
        group.push(component);
    }
    // `load_do_check_dependencies`
    for component in &group {
        let loaded = LOADED.read().clone();
        let provided = || loaded.iter().chain(&group).flat_map(|c| c.provides);
        let is = |service: &str, needed: &str| service.split('.').next() == Some(needed);
        if let Some(needed) = component
            .requires
            .iter()
            .find(|needed| !provided().any(|s| is(s, needed)))
        {
            let args = [(*needed).into(), component.name.into()];
            return Err(thd.my_error(ER_COMPONENTS_CANT_SATISFY_DEPENDENCY, &args));
        }
    }
    Ok(group)
}

/// `dynamic_loader_imp::load`: all of a group, or none of it. What no variable of theirs took stays in `given`.
pub fn load(thd: &mut Thd, urns: &[String], given: &mut Given) -> Result<(), Reported> {
    let group = group_of(thd, urns)?;
    for (i, component) in group.iter().enumerate() {
        if let Err(error) = start(thd, &component.parts, given) {
            if let StartError::Variable(name) = error {
                log_err!(ERROR_LEVEL, component.registration_failed, name);
            }
            group[..i].iter().rev().for_each(|c| stop(thd, &c.parts));
            return Err(thd.my_error(ER_COMPONENTS_LOAD_CANT_INITIALIZE, &[component.name.into()]));
        }
    }
    LOADED.write().extend(group);
    Ok(())
}

/// `dynamic_loader_imp::unload`: all of a group, or none of it.
pub fn unload(thd: &mut Thd, urns: &[String]) -> Result<(), Reported> {
    let mut group: Vec<&'static Component> = Vec::new();
    for urn in urns {
        let file = urn.strip_prefix("file://");
        let loaded = LOADED.read().iter().copied().find(|c| Some(c.file) == file);
        let Some(component) = loaded else {
            return Err(thd.my_error(ER_COMPONENTS_UNLOAD_NOT_LOADED, &[urn.into()]));
        };
        if group.iter().any(|c| std::ptr::eq(*c, component)) {
            return Err(thd.my_error(ER_COMPONENTS_UNLOAD_DUPLICATE_IN_GROUP, &[urn.into()]));
        }
        group.push(component);
    }
    for component in group.iter().rev() {
        stop(thd, &component.parts);
        LOADED.write().retain(|c| !std::ptr::eq(*c, *component));
    }
    Ok(())
}

/// At the end of the server
pub fn deinit(thd: &mut Thd) {
    let loaded = std::mem::take(&mut *LOADED.write());
    loaded.iter().rev().for_each(|c| stop(thd, &c.parts));
}
