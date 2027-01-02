// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/handler.cc (engines by name, ha_create_table, ha_delete_table).

//! The storage engines of the server, and what is asked of one for a table that is not open.

use crate::table_generators::set_base_columns;
use dd::dd_table_share::{OpenAs, open_table_def};
use errors::{ER_ENGINE_CANT_DROP_TABLE, ER_UNKNOWN_STORAGE_ENGINE, HaError};
use handler::*;
use session::{GLOBAL, InternalErrorHandler, Reported, Severity, SqlCondition, Thd};
use std::sync::Arc;
use strings::my_charset_utf8mb3_general_ci as system_charset_info;

/// `se_names`: the name of an engine now and before.
const SE_NAMES: [(&str, &str); 4] = [
    ("INNODB", "INNOBASE"),
    ("NDBCLUSTER", "NDB"),
    ("MEMORY", "HEAP"),
    ("MRG_MYISAM", "MERGE"),
];

pub use handler::{
    ha_install_engine as ha_initialize_handlerton, ha_remove_engine as ha_finalize_handlerton,
    installed_engines as engines,
};

/// `strnncmp_nopads` of `hton_charset()`
fn same_name(a: &str, b: &str) -> bool {
    system_charset_info.strnncoll(a.as_bytes(), b.as_bytes(), false) == 0
}

/// `ha_resolve_by_name_raw`
pub fn ha_resolve_by_name_raw(name: &str) -> Option<Arc<dyn Handlerton>> {
    engines().into_iter().find(|hton| same_name(hton.name(), name))
}

/// `ha_default_handlerton`
pub fn ha_default_handlerton(thd: &Thd) -> Option<Arc<dyn Handlerton>> {
    let name = thd.variables.default_storage_engine.as_ref()?;
    ha_resolve_by_name_raw(&String::from_utf8_lossy(name))
}

/// `ha_default_temp_handlerton`
pub fn ha_default_temp_handlerton(thd: &Thd) -> Option<Arc<dyn Handlerton>> {
    let name = thd.variables.default_tmp_storage_engine.as_ref()?;
    ha_resolve_by_name_raw(&String::from_utf8_lossy(name))
}

/// `ha_resolve_by_name`: the engine that a statement names. MySQL mixes up the two default ones.
pub fn ha_resolve_by_name(thd: &Thd, name: &str, is_temp_table: bool) -> Option<Arc<dyn Handlerton>> {
    if same_name(name, "DEFAULT") {
        return if is_temp_table {
            ha_default_handlerton(thd)
        } else {
            ha_default_temp_handlerton(thd)
        };
    }
    let old = || SE_NAMES.iter().find(|(_, old)| same_name(name, old)).map(|n| n.0);
    let hton = ha_resolve_by_name_raw(name).or_else(|| ha_resolve_by_name_raw(old()?));
    hton.filter(|h| h.flags() & HTON_NOT_USER_SELECTABLE == 0)
}

/// `ha_is_storage_engine_disabled`: `disabled_storage_engines` names it, by its name now or before.
pub fn ha_is_storage_engine_disabled(hton: &dyn Handlerton) -> bool {
    let list = GLOBAL.disabled_storage_engines.get();
    let list = list.as_deref().unwrap_or_default();
    let list = String::from_utf8_lossy(list);
    list.split(',').map(str::trim).filter(|n| !n.is_empty()).any(|name| {
        let names = SE_NAMES.iter().find(|n| same_name(name, n.0) || same_name(name, n.1));
        names.map_or(same_name(name, hton.name()), |n| {
            same_name(n.0, hton.name()) || same_name(n.1, hton.name())
        })
    })
}

/// `dd::table_storage_engine`: the engine of a table of the dictionary.
pub fn table_storage_engine(thd: &mut Thd, table: &dd::Table) -> Result<Arc<dyn Handlerton>, Reported> {
    ha_resolve_by_name_raw(&table.engine)
        .ok_or_else(|| thd.my_error(ER_UNKNOWN_STORAGE_ENGINE, &[(&table.engine).into()]))
}

/// `initialize_storage_engine` for `--default-storage-engine` and `--default-tmp-storage-engine`, once the engines are there.
pub fn initialize_default_engines() -> Result<(), error_log::Logged> {
    use session::mysqld_options::OPT;
    use session::system_variables::global_system_variables_mut;
    let wanted = [OPT.default_storage_engine.get(), OPT.default_tmp_storage_engine.get()];
    for (i, name) in wanted.into_iter().enumerate() {
        let Some(name) = name.as_deref().map(|n| String::from_utf8_lossy(n).into_owned()) else {
            continue;
        };
        let known = SE_NAMES
            .iter()
            .find(|n| same_name(&name, n.1))
            .map_or(name.as_str(), |n| n.0);
        let Some(engine) = ha_resolve_by_name_raw(known) else {
            error_log::log_err!(
                error_log::ERROR_LEVEL,
                errors::ER_UNKNOWN_UNSUPPORTED_STORAGE_ENGINE,
                &name[..]
            );
            return Err(error_log::Logged);
        };
        let mut variables = global_system_variables_mut();
        let place = match i {
            0 => &mut variables.default_storage_engine,
            _ => &mut variables.default_tmp_storage_engine,
        };
        *place = Some(session::Str::Static(engine.name()));
    }
    Ok(())
}

/// How a table is opened to be made or changed, by nobody else (`init_tmp_table_share`).
pub fn open_as<'a>(db: &'a str, table_name: &'a str, path: &'a str) -> OpenAs<'a> {
    OpenAs {
        db,
        table_name,
        path,
        category: TableCategory::User,
        tmp_table: TmpTableType::NoTmpTable,
        table_map_id: 0,
    }
}

/// `ha_create_table`: the engine makes the table and writes its private data into the object, which the caller then stores.
pub fn ha_create_table(
    thd: &mut Thd,
    path: &str,
    db: &str,
    create_info: &HaCreateInfo,
    hton: &Arc<dyn Handlerton>,
    table_def: &mut dd::Table,
) -> Result<(), Reported> {
    let whole = Arc::new(table_def.clone());
    let share = open_table_def(thd, &whole, &open_as(db, &table_def.name, path), hton.clone())?;
    let share = Arc::new(if share.vfields > 0 {
        set_base_columns(thd, share)?
    } else {
        share
    });
    match hton.create_table(thd, path, &share, create_info, table_def) {
        Ok(()) => {
            note_atomicity(thd, hton);
            Ok(())
        }
        Err(e) => {
            // The engine has told it already.
            if e == HaError(-1) {
                thd.check_error()?;
            }
            let reported = Table::new(share).print_error(thd, e);
            thd.check_error().and(Err(reported))
        }
    }
}

/// The log hears whether what the engine has done commits with the dictionary.
pub fn note_atomicity(thd: &mut Thd, hton: &Arc<dyn Handlerton>) {
    if hton.flags() & HTON_SUPPORTS_ATOMIC_DDL == 0 {
        crate::statement_log::is_not_atomic(thd);
    }
}

/// `Ha_delete_table_error_handler`: what stopped a table from being deleted is only a warning before the error.
struct AsWarnings;

impl InternalErrorHandler for AsWarnings {
    fn handle_condition(&mut self, condition: &mut SqlCondition) -> bool {
        condition.severity = Severity::Warning;
        false
    }
    fn as_any(self: Box<Self>) -> Box<dyn std::any::Any> {
        self
    }
}

/// `ha_delete_table`. With `generate_warning` a warning says what the engine has against it.
pub fn ha_delete_table(
    thd: &mut Thd,
    hton: &Arc<dyn Handlerton>,
    path: &str,
    db: &str,
    alias: &str,
    table_def: &dd::Table,
    generate_warning: bool,
) -> HaResult<()> {
    let Err(error) = hton.delete_table(thd, path, table_def) else {
        return Ok(());
    };
    if generate_warning {
        let mut share = TableShare::new(hton.clone());
        (share.db, share.table_name, share.normalized_path) = (db.into(), alias.into(), path.into());
        thd.push_internal_handler(Box::new(AsWarnings));
        let _ = Table::new(Arc::new(share)).print_error(thd, error);
        thd.pop_internal_handler();
    }
    Err(error)
}

/// The error of a DROP after `ha_delete_table` failed, for `name`, `db.table`.
pub fn cannot_drop(thd: &mut Thd, error: HaError, name: &str) -> Reported {
    let code = match error {
        HaError::ROW_IS_REFERENCED => return thd.my_error(errors::ER_ROW_IS_REFERENCED, &[]),
        HaError(libc::ENOENT) | HaError::NO_SUCH_TABLE => errors::ER_ENGINE_CANT_DROP_MISSING_TABLE,
        _ => ER_ENGINE_CANT_DROP_TABLE,
    };
    thd.my_error(code, &[name.into()])
}
