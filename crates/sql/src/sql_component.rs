// Copyright (c) 2016, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_component.cc, sql/server_component/persistent_dynamic_loader.cc, sql/sql_plugin.cc (mysql_install_plugin,
// mysql_uninstall_plugin, plugin_load).

//! INSTALL and UNINSTALL of components and plugins: the rows of `mysql.component` and `mysql.plugin`, which the next start reads.

use crate::auth::{delete_rows_of, for_each_row, get_field, get_number, put_field, put_number};
use crate::lock::lock_table_names;
use crate::lock_tables::check_is_locked;
use crate::locked_tables::{close_locked_tables, open_and_lock_tables};
use crate::set_var;
use crate::sql_base::tdc_remove_table;
use crate::sql_parse::Command;
use crate::table::TableName;
use crate::transaction::{trans_commit_implicit, trans_commit_stmt, trans_rollback_implicit, trans_rollback_stmt};
use ::auth::check_table_access;
use components::{Given, plugins};
use error_log::{ERROR_LEVEL, log_err};
use errors::*;
use handler::Table;
use parser::{InstallComponentSetElement, LexString};
use session::auth_acls::{DELETE_ACL, INSERT_ACL};
use session::{DiagnosticsArea, Reported, Severity, Thd};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

const COMPONENT_ID: usize = 0;
const GROUP_ID: usize = 1;
const COMPONENT_URN: usize = 2;

/// `s_group_id`: the last one that was given
static GROUP: AtomicU64 = AtomicU64::new(0);

fn text(name: &[u8]) -> String {
    String::from_utf8_lossy(name).into_owned()
}

/// `open_component_table` and its errors
fn with_component_table(
    thd: &mut Thd,
    acl: u64,
    work: impl FnOnce(&mut Thd, &mut Table) -> Result<(), Reported>,
) -> Result<(), Reported> {
    let incorrect = |thd: &mut Thd, _| thd.my_error(ER_COMPONENT_TABLE_INCORRECT, &[]);
    check_table_access(thd, acl, b"mysql", b"component", false).map_err(|e| incorrect(thd, e))?;
    let name = TableName {
        db: "mysql".into(),
        table_name: "component".into(),
    };
    check_is_locked(thd, &name).map_err(|e| incorrect(thd, e))?;
    with_table(thd, "component", work)
}

/// Does something while the components or plugins change. A table that has gone with them is not open any more.
fn change_loaded<R>(change: impl FnOnce() -> R) -> R {
    let before = perfschema::loaded_tables();
    let result = change();
    let now = perfschema::loaded_tables();
    for table in before.iter().filter(|t| !now.iter().any(|n| std::ptr::eq(*n, **t))) {
        tdc_remove_table(table.schema, table.name);
    }
    result
}

/// Does something with a table of `mysql` in a transaction that ends with it.
fn with_table(
    thd: &mut Thd,
    table: &str,
    work: impl FnOnce(&mut Thd, &mut Table) -> Result<(), Reported>,
) -> Result<(), Reported> {
    let name = TableName {
        db: "mysql".into(),
        table_name: table.into(),
    };
    let mut tables = open_and_lock_tables(thd, &[name], true)?;
    let result = work(thd, &mut tables[0]).and_then(|()| trans_commit_stmt(thd));
    if result.is_err() {
        trans_rollback_stmt(thd);
    }
    close_locked_tables(thd, tables);
    match result {
        Ok(()) => trans_commit_implicit(thd),
        Err(reported) => {
            let _ = trans_rollback_implicit(thd);
            Err(reported)
        }
    }
}

/// INSTALL COMPONENT
pub fn install_component(
    command: Command,
    urns: &[LexString],
    set: Vec<InstallComponentSetElement>,
) -> Result<(), Reported> {
    let Command {
        thd,
        text: statement,
        param_list,
        params,
        ..
    } = command;
    // `acquire_shared_backup_lock`
    lock_table_names(thd, &[], false, true)?;
    let urns: Vec<String> = urns.iter().map(|urn| text(urn)).collect();
    // `urns_use_explicit_scheme_service`
    for urn in &urns {
        if let Some((scheme, _)) = urn.split_once("://")
            && scheme.contains('.')
        {
            return Err(thd.my_error(ER_COMPONENTS_NO_SCHEME_SERVICE, &[scheme.into(), urn.into()]));
        }
    }
    let values = set_var::values_of_install(thd, (statement, param_list, params), &urns, set)?;
    let mut given: Given = values
        .iter()
        .map(|v| (v.name.replace('_', "-"), v.text.clone()))
        .collect();
    with_component_table(thd, INSERT_ACL, |thd, table| {
        let group = GROUP.fetch_add(1, Relaxed) + 1;
        for urn in &urns {
            table.restore_default_values();
            table.next_number_field = table.share.found_next_number_field;
            put_number(thd, table, GROUP_ID, Some(group));
            put_field(thd, table, COMPONENT_URN, urn.as_bytes());
            let written = table.ha_write_row(thd);
            table.next_number_field = None;
            written.map_err(|HaError(number)| {
                thd.my_error(ER_COMPONENT_MANIPULATE_ROW_FAILED, &[urn.into(), number.into()])
            })?;
        }
        components::load(thd, &urns, &mut given)
    })?;
    let done = match list_of(&given) {
        Some(names) => Err(thd.my_error(ER_INSTALL_COMPONENT_SET_UNUSED_VALUE, &[(&names).into()])),
        None => set_var::set_installed_values(thd, values),
    };
    if done.is_err() {
        // The error of the statement is the one that is there; while it stands, no table can be read.
        thd.push_diagnostics_area(DiagnosticsArea::default());
        let _ = forget_components(thd, &urns);
        thd.pop_diagnostics_area();
        return done;
    }
    thd.my_ok(0, 0, b"");
    Ok(())
}

/// `a, b and c`: what no variable has taken
fn list_of(given: &Given) -> Option<String> {
    let names: Vec<&str> = given.iter().map(|(name, _)| name.as_str()).collect();
    let (last, others) = names.split_last()?;
    Some(match others {
        [] => last.to_string(),
        _ => format!("{} and {last}", others.join(", ")),
    })
}

/// Takes the rows away and the components with them, or nothing.
fn forget_components(thd: &mut Thd, urns: &[String]) -> Result<(), Reported> {
    with_component_table(thd, DELETE_ACL, |thd, table| {
        for urn in urns {
            let mut ids = Vec::new();
            for_each_row(thd, table, None, |thd, row| {
                if get_field(thd, row, COMPONENT_URN)? == urn.as_bytes() {
                    ids.push(get_field(thd, row, COMPONENT_ID)?);
                }
                Ok(())
            })?;
            if ids.is_empty() {
                thd.push_warning(Severity::Warning, ER_WARN_UNLOAD_THE_NOT_PERSISTED, &[urn.into()]);
            }
            for id in ids {
                delete_rows_of(thd, table, &[(COMPONENT_ID, &id)])?;
            }
        }
        change_loaded(|| components::unload(thd, urns))
    })
}

/// UNINSTALL COMPONENT
pub fn uninstall_component(thd: &mut Thd, urns: &[LexString]) -> Result<(), Reported> {
    lock_table_names(thd, &[], false, true)?;
    let urns: Vec<String> = urns.iter().map(|urn| text(urn)).collect();
    forget_components(thd, &urns)?;
    thd.my_ok(0, 0, b"");
    Ok(())
}

/// INSTALL PLUGIN
pub fn install_plugin(thd: &mut Thd, name: &[u8], soname: &[u8]) -> Result<(), Reported> {
    check_table_access(thd, INSERT_ACL, b"mysql", b"plugin", false)?;
    lock_table_names(thd, &[], false, true)?;
    plugins::install(thd, &text(name), &text(soname))?;
    let written = with_table(thd, "plugin", |thd, table| {
        table.restore_default_values();
        put_field(thd, table, 0, name);
        put_field(thd, table, 1, soname);
        table.ha_write_row(thd).map_err(|error| table.print_error(thd, error))
    });
    if let Err(reported) = written {
        thd.push_diagnostics_area(DiagnosticsArea::default());
        let _ = plugins::uninstall(thd, &text(name));
        thd.pop_diagnostics_area();
        return Err(reported);
    }
    thd.my_ok(0, 0, b"");
    Ok(())
}

/// UNINSTALL PLUGIN
pub fn uninstall_plugin(thd: &mut Thd, name: &[u8]) -> Result<(), Reported> {
    check_table_access(thd, DELETE_ACL, b"mysql", b"plugin", false)?;
    lock_table_names(thd, &[], false, true)?;
    change_loaded(|| plugins::uninstall(thd, &text(name)))?;
    with_table(thd, "plugin", |thd, table| delete_rows_of(thd, table, &[(0, name)]))?;
    thd.my_ok(0, 0, b"");
    Ok(())
}

fn log_error(thd: &mut Thd) {
    let told = thd.da().error().map(|e| text(&e.message_text));
    if let Some(told) = told {
        log_err!(ERROR_LEVEL, ER_LOG_PRINTF_MSG, &told);
    }
    thd.da().reset_status();
}

/// `plugin_load`, `mysql_persistent_dynamic_loader_imp::init`: what was installed when the server stopped. An error is told in the log, and
/// the server starts without the one that has it. `plugin_load`: the values of `--plugin-load` and `--plugin-load-add`.
/// `skip_plugin_table`: `--skip-grant-tables`.
pub fn init(thd: &mut Thd, plugin_load: &[String], skip_plugin_table: bool) {
    for item in plugin_load
        .iter()
        .flat_map(|list| list.split([';', ':']))
        .filter(|item| !item.is_empty())
    {
        let (name, soname) = match item.split_once('=') {
            Some((name, soname)) => (Some(name), soname),
            None => (None, item),
        };
        let soname = if soname.contains('.') {
            soname.into()
        } else {
            format!("{soname}.so")
        };
        if plugins::load(thd, name, &soname).is_err() {
            log_error(thd);
        }
    }
    let mut installed = Vec::new();
    let mut groups: BTreeMap<u64, Vec<String>> = BTreeMap::new();
    let read_plugins = |thd: &mut Thd, table: &mut Table| {
        for_each_row(thd, table, None, |thd, row| {
            installed.push((text(&get_field(thd, row, 0)?), text(&get_field(thd, row, 1)?)));
            Ok(())
        })
    };
    let read = match skip_plugin_table {
        true => Ok(()),
        false => with_table(thd, "plugin", read_plugins),
    };
    let read = read.and_then(|()| {
        with_table(thd, "component", |thd, table| {
            for_each_row(thd, table, None, |thd, row| {
                let group = get_number(thd, row, GROUP_ID)?.unwrap_or(0);
                GROUP.fetch_max(group, Relaxed);
                let urn = text(&get_field(thd, row, COMPONENT_URN)?);
                groups.entry(group).or_default().push(urn);
                Ok(())
            })
        })
    });
    if read.is_err() {
        log_error(thd);
    }
    for (name, soname) in installed {
        if plugins::install(thd, &name, &soname).is_err() {
            log_error(thd);
        }
    }
    for urns in groups.values() {
        if components::load(thd, urns, &mut Given::new()).is_err() {
            log_error(thd);
        }
    }
}
