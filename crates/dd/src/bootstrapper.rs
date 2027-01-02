// Copyright (c) 2014, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/dd/impl/bootstrap/bootstrapper.cc, sql/dd/impl/dictionary_impl.cc (Dictionary_impl::init),
// sql/dd/performance_schema/init.cc.

//! The dictionary at the start of the server. Its tables are made by the statements of `tables::TABLES`, with a new data directory
//! in InnoDB too, else only in memory: their places in `mysql.ibd` are always the same, so that they can be read before the
//! dictionary is. Then the server goes on with what is in them.

use crate::cache::{
    Change, Dictionary, DictionaryTables, SdiFiles, StorageAdapter, StorageError, dictionary, set_dictionary,
};
use crate::dd_schema::create_schema;
use crate::dd_table_share::{OpenAs, open_table_def};
use crate::properties::Properties;
use crate::raw_table::OpenTables;
use crate::sdi::{DD_VERSION, MYSQL_VERSION_ID, SDI_VERSION};
use crate::tables::{TABLES, TableType, rows};
use crate::types::{TableHidden, Tablespace};
use crate::{DictionaryClient, Kind};
use error_log::{ERROR_LEVEL, INFORMATION_LEVEL, Logged, WARNING_LEVEL, log_err};
use errors::*;
use handler::{ExternalLock, Handlerton, TableCategory, TmpTableType};
use session::query_options::OPTION_NO_FOREIGN_KEY_CHECKS;
use session::{GLOBAL, Reported, Thd, ThdShared, ThreadType};
use std::path::Path;
use std::sync::Arc;
use strings::{CharsetInfo, my_charset_utf8mb3_general_ci as system_charset_info, my_charset_utf8mb4_0900_ai_ci};

pub const MYSQL_SCHEMA_NAME: &str = "mysql";
pub const INFORMATION_SCHEMA_NAME: &str = "information_schema";
pub const PERFORMANCE_SCHEMA_DB_NAME: &str = "performance_schema";

/// `is_dd_schema_name`
pub fn is_dd_schema_name(name: &str) -> bool {
    name == MYSQL_SCHEMA_NAME
}

fn failed(text: &str) -> Logged {
    log_err!(ERROR_LEVEL, ER_LOG_PRINTF_MSG, text);
    log_err!(ERROR_LEVEL, ER_DD_INIT_FAILED);
    Logged
}

fn storage_failed(error: StorageError) -> Logged {
    failed(&match error {
        StorageError::Read(path, e) | StorageError::Write(path, e) => format!("{}: {e}", path.display()),
        StorageError::Invalid(path, reason) => format!("{}: {reason:?}", path.display()),
        StorageError::Tables(raised) => {
            let error = raised.last().expect("the error is the last");
            String::from_utf8_lossy(&error.message_text).into_owned()
        }
    })
}

/// The session in which the server sets up its dictionary.
pub fn new_bootstrap_session(initialize: bool) -> Thd {
    let mut thd = Thd::from_shared(Arc::new(ThdShared::new_system(1)));
    thd.system_thread = if initialize {
        ThreadType::DdInitialize
    } else {
        ThreadType::DdRestart
    };
    thd.set_time();
    thd
}

/// What the dictionary needs of InnoDB and of the statements above it.
pub struct Ddse<'a> {
    pub engine: Arc<dyn Handlerton>,
    /// `mysql` and `innodb_system`
    pub tablespaces: Vec<Tablespace>,
    /// Those that are told of when the dictionary is there: the temporary one, and the undo logs'
    pub later_tablespaces: Vec<Tablespace>,
    /// `dd::execute_query`
    pub execute_query: &'a dyn Fn(&mut Thd, &str) -> Result<(), Reported>,
}

fn reported(thd: &mut Thd, result: Result<(), Reported>) -> Result<(), Logged> {
    result.map_err(|Reported { .. }| {
        let text = thd.da().error().map(|e| e.message_text.clone()).unwrap_or_default();
        failed(&String::from_utf8_lossy(&text))
    })
}

/// The dictionary as files, with the schemas of every server, for an empty data directory: tests that have no InnoDB use it.
pub fn init_files(datadir: &Path) -> Result<(), Logged> {
    let files = SdiFiles::create(datadir).map_err(storage_failed)?;
    set_dictionary(Dictionary::new(Box::new(files)).map_err(storage_failed)?);
    let mut thd = Thd::from_shared(Arc::new(ThdShared::new_system(1)));
    thd.set_time();
    let made = create_directory(&mut thd, datadir, MYSQL_SCHEMA_NAME)
        .and_then(|()| create_schema(&mut thd, MYSQL_SCHEMA_NAME, my_charset_utf8mb4_0900_ai_ci, false))
        .and_then(|_| create_schemas(&mut thd, datadir));
    reported(&mut thd, made)
}

/// `Dictionary_impl::init`: with `initialize` for an empty data directory (`DD_INITIALIZE`), else on what is there
/// (`DD_RESTART_OR_UPGRADE`).
pub fn init(datadir: &Path, initialize: bool, ddse: &Ddse) -> Result<(), Logged> {
    let storage = Arc::new(DictionaryTables::new(ddse.engine.clone()));
    set_dictionary(Dictionary::new(Box::new(storage.clone())).map_err(storage_failed)?);
    let mut thd = new_bootstrap_session(initialize);
    thd.variables.explicit_defaults_for_timestamp = true;
    thd.variables.option_bits |= OPTION_NO_FOREIGN_KEY_CHECKS;
    let result = init_dictionary(&mut thd, datadir, initialize, &storage, ddse);
    error_log::set_thread_id(0);
    result
}

fn init_dictionary(
    thd: &mut Thd,
    datadir: &Path,
    initialize: bool,
    storage: &Arc<DictionaryTables>,
    ddse: &Ddse,
) -> Result<(), Logged> {
    let made = create_tables(thd, datadir, initialize, ddse);
    reported(thd, made)?;
    let mut shares = Vec::with_capacity(TABLES.len());
    for table in &TABLES {
        let share = open_dd_table(thd, table.name, ddse);
        let done = share.map(|share| shares.push(share));
        reported(thd, done)?;
    }
    let recovered = ddse.engine.recover_dictionary();
    let recovered = recovered.map_err(|e| thd.my_error(errors::ER_GET_ERRNO, &[e.0.into(), (&e.text()).into()]));
    reported(thd, recovered)?;
    let core = storage.tables_are_there(shares);
    if initialize {
        // `flush_meta_data`
        let changes: Vec<Change> = core.into_iter().map(Change::Store).collect();
        storage.commit(&changes, 0, None).map_err(storage_failed)?;
        let mut properties = version_properties();
        properties.set("SYSTEM_TABLES", system_tables(&changes).raw_string());
        dictionary().reload().map_err(storage_failed)?;
        let populated = populate_tables(thd, datadir, ddse);
        reported(thd, populated)?;
        storage
            .with_tables(ExternalLock::Write, populate)
            .map_err(storage_failed)?;
        storage.set_properties(&properties).map_err(storage_failed)?;
        log_err!(INFORMATION_LEVEL, ER_DD_VERSION_INSTALLED, DD_VERSION);
        return Ok(());
    }
    check_properties(&storage.properties().map_err(storage_failed)?)?;
    dictionary().reload().map_err(storage_failed)?;
    if DictionaryClient::fetch_global_component_names(thd, Kind::Schema).is_empty() {
        log_err!(ERROR_LEVEL, ER_DD_SCHEMA_NOT_FOUND, MYSQL_SCHEMA_NAME);
        return Err(Logged);
    }
    log_err!(INFORMATION_LEVEL, ER_DD_VERSION_FOUND, DD_VERSION);
    if ddse.engine.is_dict_readonly() {
        // What MySQL writes again at each start is never written here: character sets, the texts of `information_schema`, resource groups.
        log_err!(WARNING_LEVEL, ER_DD_NO_WRITES_NO_REPOPULATION, "InnoDB", " ");
        log_err!(
            WARNING_LEVEL,
            ER_SKIP_UPDATING_METADATA_IN_SE_RO_MODE,
            "information_schema"
        );
        log_err!(WARNING_LEVEL, ER_RESOURCE_GROUP_METADATA_UPDATE_SKIPPED);
        log_err!(WARNING_LEVEL, ER_RESOURCE_GROUP_METADATA_UPDATE_SKIPPED);
    }
    Ok(())
}

/// `store_predefined_tablespace_metadata`, `create_dd_schema`, `create_tables`
fn create_tables(thd: &mut Thd, datadir: &Path, initialize: bool, ddse: &Ddse) -> Result<(), Reported> {
    for space in &ddse.tablespaces {
        DictionaryClient::store(thd, Arc::new(space.clone()))?;
    }
    if initialize {
        create_directory(thd, datadir, MYSQL_SCHEMA_NAME)?;
    }
    create_schema(thd, MYSQL_SCHEMA_NAME, my_charset_utf8mb4_0900_ai_ci, false)?;
    DictionaryClient::commit_modified_objects(thd)?;
    thd.set_db(Some(MYSQL_SCHEMA_NAME.as_bytes().into()));
    for table in &TABLES {
        (ddse.execute_query)(thd, &table.get_ddl())?;
        if table.table_type != TableType::DdseProtected {
            let made = DictionaryClient::acquire_table(thd, MYSQL_SCHEMA_NAME, table.name)?;
            let mut made = made.expect("the statement has made it");
            Arc::make_mut(&mut made).hidden = TableHidden::HiddenSystem;
            DictionaryClient::update(thd, made);
            DictionaryClient::commit_modified_objects(thd)?;
        }
    }
    Ok(())
}

fn open_dd_table(thd: &mut Thd, name: &str, ddse: &Ddse) -> Result<Arc<handler::TableShare>, Reported> {
    let def = DictionaryClient::acquire_table(thd, MYSQL_SCHEMA_NAME, name)?.expect("it was made");
    let path = format!("./{MYSQL_SCHEMA_NAME}/{name}");
    let how = OpenAs {
        db: MYSQL_SCHEMA_NAME,
        table_name: name,
        path: &path,
        category: TableCategory::Dictionary,
        tmp_table: TmpTableType::NoTmpTable,
        table_map_id: 0,
    };
    open_table_def(thd, &def, &how, ddse.engine.clone()).map(Arc::new)
}

fn create_directory(thd: &mut Thd, datadir: &Path, name: &str) -> Result<(), Reported> {
    std::fs::create_dir(datadir.join(name)).map_err(|e| {
        let errno = e.raw_os_error().unwrap_or(0);
        let text = error_log::my_strerror(&e);
        let args = [name.into(), errno.into(), (&text).into()];
        thd.my_error(ER_SCHEMA_DIR_CREATE_FAILED, &args)
    })
}

/// The schemas that every server has, and the tablespaces that InnoDB has beside those for the dictionary
/// (`DICT_RECOVERY_INITIALIZE_TABLESPACES`).
fn populate_tables(thd: &mut Thd, datadir: &Path, ddse: &Ddse) -> Result<(), Reported> {
    for space in &ddse.later_tablespaces {
        DictionaryClient::store(thd, Arc::new(space.clone()))?;
    }
    create_schemas(thd, datadir)
}

fn create_schemas(thd: &mut Thd, datadir: &Path) -> Result<(), Reported> {
    let schemas: [(&str, &CharsetInfo, bool); 2] = [
        (INFORMATION_SCHEMA_NAME, system_charset_info, false),
        (PERFORMANCE_SCHEMA_DB_NAME, my_charset_utf8mb4_0900_ai_ci, true),
    ];
    for (name, charset, has_directory) in schemas {
        if has_directory {
            create_directory(thd, datadir, name)?;
        }
        create_schema(thd, name, charset, false)?;
    }
    DictionaryClient::commit_modified_objects(thd)
}

/// `populate_tables`: the rows of the catalog, of character sets and collations, and of the resource groups
fn populate(o: &mut OpenTables) -> Result<(), Reported> {
    use strings::{MY_CS_AVAILABLE, MY_CS_COMPILED, MY_CS_HIDDEN, MY_CS_PRIMARY, all_charsets};
    let now = crate::utils::my_time_t_to_ull_datetime(session::my_micro_time() / 1_000_000);
    o.insert("catalogs", &mut |x| {
        x.number("id", &mut 1u64);
        x.text("name", &mut "def".to_owned());
        x.number("created", &mut { now });
        x.number("last_altered", &mut { now });
        x.nothing("options");
    })?;
    for cs in all_charsets() {
        let is_primary = cs.state & MY_CS_PRIMARY != 0;
        if !is_primary || cs.state & MY_CS_AVAILABLE == 0 || cs.state & MY_CS_HIDDEN != 0 {
            continue;
        }
        let mut row = rows::Charset {
            id: cs.number.into(),
            name: cs.csname.into(),
            default_collation_id: cs.number.into(),
            comment: cs.comment.into(),
            mb_max_length: cs.mbmaxlen,
        };
        o.insert("character_sets", &mut |x| rows::character_sets(&mut row, x))?;
        for cl in all_charsets() {
            if cl.csname != cs.csname || cl.state & MY_CS_AVAILABLE == 0 {
                continue;
            }
            let mut row = rows::Collation {
                id: cl.number.into(),
                name: cl.m_coll_name.into(),
                charset_id: cs.number.into(),
                is_compiled: cl.state & MY_CS_COMPILED != 0,
                sort_length: cl.strxfrm_multiply,
                no_pad: cl.pad_attribute == strings::Pad::NoPad,
            };
            o.insert("collations", &mut |x| rows::collations(&mut row, x))?;
        }
    }
    for (id, name, type_) in [(1u64, "USR_default", 2u32), (2, "SYS_default", 1)] {
        o.insert("resource_groups", &mut |x| {
            x.number("id", &mut { id });
            x.text("resource_group_name", &mut name.to_owned());
            x.number("resource_group_type", &mut { type_ });
            x.flag("resource_group_enabled", &mut true);
            // No processor is named: all are meant.
            x.text("cpu_id_mask", &mut "0".repeat(1024));
            x.number("thread_priority", &mut 0i64);
            x.nothing("options");
        })?;
    }
    // The one that stands for no reference system
    o.insert("st_spatial_reference_systems", &mut |x| {
        x.number("id", &mut 0u32);
        x.number("catalog_id", &mut 1u64);
        x.text("name", &mut String::new());
        x.number("last_altered", &mut { now });
        x.number("created", &mut { now });
        x.nothing("organization");
        x.nothing("organization_coordsys_id");
        x.text("definition", &mut String::new());
        x.nothing("description");
        x.nothing("options");
    })?;
    Ok(())
}

/// `update_versions` with a new data directory
fn version_properties() -> Properties {
    let mut p = Properties::default();
    p.set("DD_VERSION", DD_VERSION);
    // `DD_VERSION_MINOR_DOWNGRADE_THRESHOLD`
    p.set("MINOR_DOWNGRADE_THRESHOLD", DD_VERSION);
    p.set("SDI_VERSION", SDI_VERSION);
    // `IS_DD_VERSION`, `PFS_DD_VERSION`: the definitions of these schemas are as old.
    p.set("IS_VERSION", 90500);
    p.set("PS_VERSION", 90600);
    p.set("LCTN", GLOBAL.lower_case_table_names.get());
    p.set("MYSQL_VERSION_STABILITY", "LTS");
    p.set("SERVER_DOWNGRADE_THRESHOLD", 0);
    p.set("SERVER_UPGRADE_THRESHOLD", 0);
    for name in [
        "MYSQLD_VERSION_LO",
        "MYSQLD_VERSION_HI",
        "MYSQLD_VERSION",
        "MYSQLD_VERSION_UPGRADED",
    ] {
        p.set(name, MYSQL_VERSION_ID);
    }
    p
}

/// `update_properties`: where each table is, and by which statement it was made. A later version reads them by that.
fn system_tables(core: &[Change]) -> Properties {
    let mut all = Properties::default();
    for change in core {
        let Change::Store(crate::cache::Object::Table(t)) = change else {
            continue;
        };
        let def = TABLES.iter().find(|d| d.name == t.name);
        let Some(def) = def.filter(|d| d.table_type != TableType::Inert) else {
            continue;
        };
        let mut p = Properties::default();
        p.set("id", t.se_private_id);
        p.set("data", t.se_private_data.raw_string());
        p.set("space_id", t.tablespace_id.0);
        p.set("def", def.properties().raw_string());
        for (n, i) in t.indexes.iter().enumerate() {
            p.set(&format!("idx{n}"), i.se_private_data.raw_string());
        }
        for (n, c) in t.columns.iter().enumerate() {
            p.set(&format!("col{n}"), c.se_private_data.raw_string());
        }
        all.set(&t.name, p.raw_string());
    }
    all
}

/// `initialize_dd_properties` on a data directory that is there: of another version none is opened.
fn check_properties(p: &Properties) -> Result<(), Logged> {
    let Some(dd_version) = p.get::<u32>("DD_VERSION") else {
        log_err!(ERROR_LEVEL, ER_DD_NO_VERSION_FOUND);
        return Err(Logged);
    };
    if dd_version != DD_VERSION {
        log_err!(ERROR_LEVEL, ER_DD_UPGRADE_VERSION_NOT_SUPPORTED, dd_version);
        return Err(Logged);
    }
    let server = p.get::<u32>("MYSQLD_VERSION").unwrap_or(0);
    if server != MYSQL_VERSION_ID {
        log_err!(ERROR_LEVEL, ER_SERVER_UPGRADE_VERSION_NOT_SUPPORTED, server);
        return Err(Logged);
    }
    let own = GLOBAL.lower_case_table_names.get();
    match p.get::<u32>("LCTN") {
        None => log_err!(WARNING_LEVEL, ER_LCTN_NOT_FOUND, own),
        Some(lctn) if lctn != own => {
            log_err!(ERROR_LEVEL, ER_LCTN_CHANGED, own, lctn);
            return Err(Logged);
        }
        Some(_) => {}
    }
    log_err!(INFORMATION_LEVEL, ER_DD_RESTART, DD_VERSION);
    Ok(())
}
