// Copyright (c) 2005, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_plugin.cc (plugin_add, plugin_dl_add, mysql_uninstall_plugin), and the declarations of the plugins.

//! The plugins that INSTALL PLUGIN brings. Those that always run are in `session::sql_plugin`.

use crate::{Given, Parts, StartError, cannot_open, connection_control, start, stop, validate_password};
use errors::*;
use parking_lot::RwLock;
use session::sql_plugin::PLUGINS;
use session::system_variables::add_loadable;
use session::{Reported, Thd};

/// `st_mysql_plugin` of a library
pub struct LoadablePlugin {
    pub name: &'static str,
    /// The library, with its ending
    pub soname: &'static str,
    /// What `information_schema.PLUGINS` shows
    pub version: &'static str,
    pub plugin_type: &'static str,
    pub type_version: &'static str,
    pub author: &'static str,
    pub descr: &'static str,
    pub license: &'static str,
    pub parts: Parts,
}

/// `PLUGIN_LIBRARY_VERSION`
pub const LIBRARY_VERSION: &str = "1.11";

static KNOWN: &[LoadablePlugin] = &[
    LoadablePlugin {
        name: "CONNECTION_CONTROL",
        soname: "connection_control.so",
        version: "1.0",
        plugin_type: "AUDIT",
        type_version: "4.1",
        author: "Oracle Corporation",
        descr: "Connection event processing",
        license: "GPL",
        parts: connection_control::PLUGIN,
    },
    LoadablePlugin {
        name: "CONNECTION_CONTROL_FAILED_LOGIN_ATTEMPTS",
        soname: "connection_control.so",
        version: "1.0",
        plugin_type: "INFORMATION SCHEMA",
        type_version: "90704.0",
        author: "Oracle Corporation",
        descr: "I_S table providing a view into failed attempts statistics",
        license: "GPL",
        parts: connection_control::PLUGIN_OF_TABLE,
    },
    LoadablePlugin {
        name: "validate_password",
        soname: "validate_password.so",
        version: "1.1",
        plugin_type: "VALIDATE PASSWORD",
        type_version: "1.0",
        author: "Oracle Corporation",
        descr: "check password strength",
        license: "GPL",
        parts: validate_password::PLUGIN,
    },
];

static INSTALLED: RwLock<Vec<&'static LoadablePlugin>> = RwLock::new(Vec::new());

pub(crate) fn init() {
    for plugin in KNOWN {
        add_loadable(plugin.parts.system_variables);
    }
}

/// In the order in which they came
pub fn installed() -> Vec<&'static LoadablePlugin> {
    INSTALLED.read().clone()
}

/// `mysql_install_plugin`, without the row: wakes the plugin.
pub fn install(thd: &mut Thd, name: &str, soname: &str) -> Result<(), Reported> {
    let is_there = |known: &str| known.eq_ignore_ascii_case(name);
    if soname.contains('/') {
        return Err(thd.my_error(ER_UDF_NO_PATHS, &[]));
    }
    if installed().iter().any(|p| is_there(p.name)) || PLUGINS.iter().any(|p| is_there(p.name)) {
        return Err(thd.my_error(ER_UDF_EXISTS, &[name.into()]));
    }
    let mut of_library = KNOWN.iter().filter(|p| p.soname == soname).peekable();
    if of_library.peek().is_none() {
        return Err(cannot_open(thd, soname));
    }
    let Some(plugin) = of_library.find(|p| is_there(p.name)) else {
        return Err(thd.my_error(ER_CANT_FIND_DL_ENTRY, &[name.into()]));
    };
    if let Err(StartError::Init(reported)) = start(thd, &plugin.parts, &mut Given::new()) {
        return Err(reported);
    }
    INSTALLED.write().push(plugin);
    Ok(())
}

/// `--plugin-load`: one plugin of a library, or all of them
pub fn load(thd: &mut Thd, name: Option<&str>, soname: &str) -> Result<(), Reported> {
    if let Some(name) = name {
        return install(thd, name, soname);
    }
    let of_library: Vec<_> = KNOWN.iter().filter(|p| p.soname == soname).collect();
    if of_library.is_empty() {
        return Err(cannot_open(thd, soname));
    }
    of_library
        .iter()
        .try_for_each(|plugin| install(thd, plugin.name, soname))
}

/// `mysql_uninstall_plugin`, without the row
pub fn uninstall(thd: &mut Thd, name: &str) -> Result<(), Reported> {
    let plugin = installed().into_iter().find(|p| p.name.eq_ignore_ascii_case(name));
    let Some(plugin) = plugin else {
        let is_builtin = PLUGINS.iter().any(|p| p.name.eq_ignore_ascii_case(name));
        return Err(match is_builtin {
            true => thd.my_error(ER_PLUGIN_DELETE_BUILTIN, &[]),
            false => thd.my_error(ER_SP_DOES_NOT_EXIST, &["PLUGIN".into(), name.into()]),
        });
    };
    stop(thd, &plugin.parts);
    INSTALLED.write().retain(|p| !std::ptr::eq(*p, plugin));
    Ok(())
}
