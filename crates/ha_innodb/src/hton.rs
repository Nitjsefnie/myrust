// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/handler/ha_innodb.cc (innobase_hton and its functions).

//! The engine as a whole: start and end, tables made and dropped, statements and transactions of sessions.

use crate::create_table_info::*;
use crate::ddl;
use crate::dict0dd::*;
use crate::discard_import::discard_or_import;
use crate::ha_innodb::*;
use crate::ha_innopart::{HaInnopart, open_table_or_partition, two_tables};
use crate::handler0alter;
use crate::intrinsic;
use crate::tablespace::{
    dd_write_tablespace, innobase_alter_tablespace, innobase_get_tablespace_statistics, is_undo,
    is_valid_tablespace_name, new_space_id,
};
use dd::cache::Object;
use dd::{
    DictionaryClient, EnumIndexType, EnumRowFormat, EnumRule, Kind, Properties, Table as DdTable, Tablespace,
    TablespaceFile,
};
use error_log::{ERROR_LEVEL, Logged, log_err};
use errors::*;
use handler::*;
use innodb::db0err::*;
use innodb::dict0boot::*;
use innodb::dict0crea::*;
use innodb::dict0dict::*;
use innodb::dict0mem::*;
use innodb::dict0persist::dict_persist_load;
use innodb::dict0sdi::dict_sdi_set;
use innodb::dict0stats::*;
use innodb::fil0fil::*;
use innodb::fil0path::*;
use innodb::fsp0fsp::fsp_seg_inodes_per_page;
use innodb::fsp0sysspace::sys_tablespace_auto_extend_increment;
use innodb::fsp0types::*;
use innodb::ib_log;
use innodb::lock0lock::*;
use innodb::row0mysql::row_rollback_on_timeout;
use innodb::srv0start::*;
use innodb::srv0undo::*;
use innodb::trx0purge::purge_sys;
use innodb::trx0trx::*;
use innodb::trx0undo::Xid;
use innodb::univ::*;
use parking_lot::Mutex;
use session::sql_command::Sqlcom;
use session::sys_vars_hooks::{register_update, text_of};
use session::{GLOBAL, KilledState, Severity, Slot, Sqlcom, Thd, ThdShared, ThreadType};
use std::any::Any;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;

pub(crate) const ENGINE_NAME: &str = "InnoDB";

/// The directories of `innodb_init_params`, and `SysTablespace::parse_params`. The log has what is wrong.
fn directory_params(cfg: &mut srv_config_t) -> Result<(), Logged> {
    let wrong = |code: u32| {
        ib_log!(Error, code);
        Err(Logged)
    };
    let or_current = |dir: String| match dir.as_str() {
        "" => "./".into(),
        dir => fil_path_normalize(dir),
    };
    cfg.data_home = or_current(text_of(GLOBAL.innodb_data_home_dir.get()));
    cfg.undo_dir = or_current(text_of(GLOBAL.innodb_undo_directory.get()));
    cfg.log_group_home_dir = or_current(text_of(GLOBAL.innodb_log_group_home_dir.get()));
    if fil_path_is_ancestor(&cfg.undo_dir, "./") {
        return wrong(ER_INNODB_INVALID_INNODB_UNDO_DIRECTORY_LOCATION);
    }
    if let Some(dir) = GLOBAL.innodb_temp_tablespaces_dir.get() {
        check_temp_dir(&String::from_utf8_lossy(&dir))?;
    }
    if cfg.log_group_home_dir.contains(';') {
        return wrong(ER_INNODB_INVALID_LOG_GROUP_HOME_DIR);
    }
    if cfg.undo_dir.contains(';') {
        return wrong(ER_INNODB_INVALID_INNODB_UNDO_DIRECTORY);
    }
    let page_size = GLOBAL.innodb_page_size.get();
    if !srv_page_size_set(page_size as usize) {
        ib_log!(Error, ER_INNODB_INVALID_PAGE_SIZE, page_size);
        return Err(Logged);
    }
    cfg.data_file_path = text_of(GLOBAL.innodb_data_file_path.get());
    cfg.temp_data_file_path = text_of(GLOBAL.innodb_temp_data_file_path.get());
    cfg.sys_spaces().map(|_| ()).ok_or(Logged)
}

/// `innodb_temp_tablespaces_dir`.
/// shortcut: nothing is written there yet; InnoDB's temporary tables lie in the shared tablespace until sessions have their own.
fn check_temp_dir(dir: &str) -> Result<(), Logged> {
    let (code, text) = if !std::path::Path::new(dir).is_dir() {
        let text = format!("Invalid innodb_temp_tablespaces_dir: {dir}. Directory doesn't exist or not valid");
        (ER_IB_ERR_TEMP_TABLESPACE_DIR_DOESNT_EXIST, text)
    } else if dir.contains(';') {
        let text = format!("Invalid innodb_temp_tablespaces dir: {dir}. Path cannot contain ;");
        (ER_IB_ERR_TEMP_TABLESPACE_DIR_CONTAINS_SEMICOLON, text)
    } else if fil_path_is_ancestor("./", dir) {
        let text = format!(
            "Invalid innodb_temp_tablespaces_dir={dir}. This path should not be a subdirectory of the datadir."
        );
        (ER_IB_ERR_TEMP_TABLESPACE_DIR_SUBDIR_OF_DATADIR, text)
    } else {
        return Ok(());
    };
    ib_log!(Error, code, &text);
    Err(Logged)
}

/// `dblwr::dir`. A name alone gets a `#`, so that it can be no schema's.
fn doublewrite_dir() -> String {
    let dir = text_of(GLOBAL.innodb_doublewrite_dir.get());
    match dir.as_str() {
        "" => ".".into(),
        dir if dir.starts_with(['#', '.', '/']) => dir.into(),
        dir => format!("#{dir}"),
    }
}

/// `innodb_init_params`: what the options say, for the data directory that is the current one. The page size is set.
pub fn innodb_init_params(initialize: bool) -> Result<srv_config_t, Logged> {
    let mut cfg = srv_config_t::new(".");
    directory_params(&mut cfg)?;
    cfg.create_new_db = Some(initialize);
    cfg.doublewrite_dir = doublewrite_dir();
    cfg.buffer_pool_size = GLOBAL.innodb_buffer_pool_size.get() as usize;
    cfg.redo_log_capacity = GLOBAL.innodb_redo_log_capacity.get();
    // OFF and `DETECT_ONLY` write no copies.
    cfg.doublewrite = matches!(GLOBAL.innodb_doublewrite.get(), 1 | 3 | 5);
    row_rollback_on_timeout.store(GLOBAL.innodb_rollback_on_timeout.get(), Relaxed);
    innobase_deadlock_detect.store(GLOBAL.innodb_deadlock_detect.get(), Relaxed);
    register_update("innobase_deadlock_detect_update", |_, _, _| {
        innobase_deadlock_detect.store(GLOBAL.innodb_deadlock_detect.get(), Relaxed);
        Ok(())
    });
    cfg.rollback_segments = GLOBAL.innodb_rollback_segments.get() as usize;
    let list = text_of(GLOBAL.innodb_directories.get());
    let directories = std::iter::once(cfg.data_home.as_str()).chain(list.split(';'));
    let directories = directories.map(|d| d.trim_matches(['"', '\'']).trim());
    cfg.directories = directories.filter(|d| !d.is_empty()).map(str::to_owned).collect();
    let set_increment = || {
        let increment = GLOBAL.innodb_autoextend_increment.get();
        sys_tablespace_auto_extend_increment.store(increment as u32, Relaxed);
    };
    set_increment();
    register_update("innodb_autoextend_increment_update", move |_, _, _| {
        set_increment();
        Ok(())
    });
    srv_undo_log_truncate.store(GLOBAL.innodb_undo_log_truncate.get(), Relaxed);
    srv_max_undo_tablespace_size.store(GLOBAL.innodb_max_undo_log_size.get(), Relaxed);
    register_update("innodb_undo_update", |_, _, _| {
        srv_undo_log_truncate.store(GLOBAL.innodb_undo_log_truncate.get(), Relaxed);
        srv_max_undo_tablespace_size.store(GLOBAL.innodb_max_undo_log_size.get(), Relaxed);
        purge_sys().wake();
        Ok(())
    });
    register_update("innodb_rollback_segments_update", |_, _, _| {
        // A full disk leaves the number as it was.
        let _ = undo_add_rsegs(GLOBAL.innodb_rollback_segments.get() as u32);
        Ok(())
    });
    Ok(cfg)
}

/// What a session has in InnoDB: `innodb_session_t`
#[derive(Default)]
pub struct innodb_session_t {
    /// Away only while a row is read, which needs the session beside it.
    pub(crate) trx: Option<Box<trx_t>>,
    pub n_mysql_tables_in_use: usize,
    /// `m_open_tables`: the temporary tables of the server itself, by name
    pub(crate) intrinsic_tables: HashMap<String, Arc<dict_table_t>>,
}

impl Slot for innodb_session_t {}

/// `check_trx_exists`: the transaction of the session, which a kill wakes where it waits for a lock.
pub(crate) fn thd_to_trx(thd: &mut Thd) -> &mut trx_t {
    let shared = thd.shared.clone();
    thd.slot::<innodb_session_t>().trx.get_or_insert_with(|| {
        let mut trx = Box::new(trx_t::default());
        let of = trx.shared.clone();
        crate::srv0srv::add_session(&of, &shared);
        trx.owner = Some(Box::new(Owner { thd: shared, trx: of }));
        trx
    })
}

struct Owner {
    thd: Arc<ThdShared>,
    trx: Arc<trx_shared_t>,
}

impl trx_owner_t for Owner {
    fn is_killed(&self) -> bool {
        self.thd.killed() != KilledState::NotKilled
    }

    fn wait_begins(&self) {
        let trx = self.trx.clone();
        // An older kill was that of another statement.
        trx.killed.store(false, Relaxed);
        self.thd.enter_cond(move || lock_trx_kill(&trx));
        if self.is_killed() {
            lock_trx_kill(&self.trx);
        }
    }

    fn wait_ends(&self) {
        self.thd.exit_cond();
    }
}

/// `thd_get_trx_isolation`
pub(crate) fn tx_isolation(thd: &Thd) -> isolation_level_t {
    match thd.tx_isolation {
        0 => READ_UNCOMMITTED,
        1 => READ_COMMITTED,
        2 => REPEATABLE_READ,
        _ => SERIALIZABLE,
    }
}

/// `innobase_register_trx`
pub(crate) fn register_trx(thd: &mut Thd, hton: &Arc<dyn Handlerton>) {
    trans_register_ha(thd, false, hton);
    if thd.in_multi_stmt_transaction_mode() {
        trans_register_ha(thd, true, hton);
    }
}

/// The end of a statement for one table: `ha_innobase::external_lock(F_UNLCK)`
pub(crate) fn statement_unlocks(thd: &mut Thd) -> DbResult<()> {
    // Of a statement in a function or a trigger the one around it is the end.
    let autocommit = !thd.in_multi_stmt_transaction_mode() && thd.in_sub_stmt == 0;
    let s = thd.slot::<innodb_session_t>();
    s.n_mysql_tables_in_use = s.n_mysql_tables_in_use.saturating_sub(1);
    if s.n_mysql_tables_in_use > 0 {
        return Ok(());
    }
    let trx = thd_to_trx(thd);
    if autocommit && trx.is_started() {
        return trx.commit();
    }
    if trx.isolation_level <= READ_COMMITTED {
        trx.close_read_view();
    }
    Ok(())
}

/// `dd_open_table`: the table as InnoDB works with it, and its file
pub(crate) fn open_dict_table(t: &DdTable) -> DbResult<Arc<dict_table_t>> {
    if let Some(d) = dict_sys().get(t.se_private_id) {
        return Ok(d);
    }
    let d = Arc::new(dd_fill_dict_table(t)?);
    if d.flags2 & DICT_TF2_DISCARDED == 0 && d.space != TRX_SYS_SPACE && !fsp_is_system_temporary(d.space) {
        let path = fil_system().get_scanned_filename_by_space_id(d.space);
        let path = path.unwrap_or_else(|| format!("./{}.ibd", d.name));
        fil_ibd_open(d.space, &fil_path_to_space_name(&path), &path)?;
    }
    dict_sys().add(d);
    dict_sys().get(t.se_private_id).ok_or(dberr_t::DB_TABLE_NOT_FOUND)
}

/// `MYSQL_XID_PREFIX`: the server has named the transaction itself.
const MYSQL_XID_PREFIX: &[u8] = b"MySQLXid";

fn to_xid(x: &XaXid) -> Xid {
    Xid {
        format_id: x.format_id,
        gtrid_length: x.gtrid.len(),
        bqual_length: x.bqual.len(),
        data: [&x.gtrid[..], &x.bqual[..]].concat(),
    }
}

fn from_xid(x: &Xid) -> XaXid {
    let (gtrid, rest) = x.data.split_at(x.gtrid_length.min(x.data.len()));
    XaXid {
        format_id: x.format_id,
        gtrid: gtrid.to_vec(),
        bqual: rest[..x.bqual_length.min(rest.len())].to_vec(),
    }
}

pub struct InnobaseHton {
    srv: Mutex<Option<srv_t>>,
    /// Transactions of XA that wait for their second phase
    prepared: Mutex<Vec<(XaXid, Box<trx_t>)>>,
}

impl std::fmt::Debug for InnobaseHton {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(ENGINE_NAME)
    }
}

/// A key part of an index on the members of a JSON array
pub(crate) fn is_array(t: &DdTable, e: &dd::IndexElement) -> bool {
    t.columns[e.column_opx as usize].options.get_bool("is_array") == Some(true)
}

impl InnobaseHton {
    /// `innobase_init`, `innobase_ddse_dict_init`: opens the files, or makes them, and applies the redo log.
    pub fn start(cfg: &srv_config_t) -> DbResult<Arc<InnobaseHton>> {
        if cfg.doublewrite && cfg.doublewrite_dir != "." {
            let text = format!("Using {} as doublewrite directory", cfg.doublewrite_dir);
            ib_log!(Information, ER_IB_MSG_DBLWR_1325, &text);
        }
        let srv = srv_start(cfg)?;
        Ok(Arc::new(InnobaseHton {
            srv: Mutex::new(Some(srv)),
            prepared: Mutex::default(),
        }))
    }

    /// `innobase_dict_recover`: once the dictionary is there, rolls back what a crash interrupted, and begins to purge. `find`
    /// gives the dictionary's table with a `se_private_id`.
    pub fn dict_recover(
        &self,
        cfg: &srv_config_t,
        find: impl Fn(table_id_t) -> Option<Arc<DdTable>> + Send + Sync + 'static,
        tablespaces: &[Arc<Tablespace>],
    ) -> DbResult<()> {
        crate::vcol::init();
        tablespaces.iter().for_each(|t| open_tablespace(t));
        dict_sys().set_loader(Some(Box::new(move |id| {
            find(id).map(|t| open_table_or_partition(&t, id)).transpose()
        })));
        let mut srv = self.srv.lock();
        let Some(srv) = &mut *srv else { return Ok(()) };
        dict_persist_load(&srv.recovery.metadata)?;
        for mut trx in srv.rollback_recovered(cfg)? {
            match trx
                .xid()
                .filter(|x| !x.data.starts_with(MYSQL_XID_PREFIX))
                .map(from_xid)
            {
                Some(xid) => self.prepared.lock().push((xid, Box::new(trx))),
                // shortcut: no binary log yet that could know better: what the server itself has prepared is rolled back.
                None => trx.rollback()?,
            }
        }
        innodb::log0ddl::recover()
    }

    /// `innodb_shutdown`
    pub fn shutdown(&self) -> DbResult<()> {
        // They are there again after the next start.
        self.prepared.lock().iter_mut().for_each(|(_, trx)| trx.forget());
        let Some(srv) = self.srv.lock().take() else {
            return Ok(());
        };
        if GLOBAL.innodb_fast_shutdown.get() == 0 {
            purge_sys().purge_all()?;
        }
        srv.shutdown()
    }

    pub(crate) fn create(
        thd: &mut Thd,
        name: &str,
        share: &TableShare,
        info: &HaCreateInfo,
        t: &mut DdTable,
    ) -> HaResult<()> {
        let unsupported = !t.partitions.is_empty()
            || t.indexes.iter().any(|i| {
                matches!(i.type_, EnumIndexType::Fulltext | EnumIndexType::Spatial)
                    || i.elements.iter().any(|e| is_array(t, e))
            });
        if unsupported {
            return Err(HaError::UNSUPPORTED);
        }
        if is_aux_table_name(name) {
            let name = name.trim_start_matches("./");
            let text = format!("Invalid table name. `{name}` has the form of an FTS auxiliary table name").into_bytes();
            thd.push_warning_text(Severity::Warning, ER_WRONG_TABLE_NAME, text);
            return Err(HaError::WRONG_TABLE_NAME);
        }
        check_index_names(thd, t)?;
        if has_fk_on_s_base_col(t, share) {
            return Err(convert_error(dberr_t::DB_NO_FK_ON_S_BASE_COL));
        }
        if is_dd_table(thd, info) {
            return Self::create_dd_table(thd, t).map_err(convert_error);
        }
        let temporary = share.tmp_table != TmpTableType::NoTmpTable;
        let space_name = fil_path_to_space_name(name);
        let truncated;
        let info = match thd.sql_command {
            // `innobase_truncate`: the flags of the table stay, whatever the default is today.
            Sqlcom::Truncate => {
                truncated = HaCreateInfo {
                    row_type: real_row_type(t.row_format),
                    ..info.clone()
                };
                &truncated
            }
            _ => info,
        };
        let mut options = create_table_info_t::new(thd, info, &space_name, false);
        options.prepare_create_table()?;
        let (table_flags, own_file, shared) = (options.flags, options.use_file_per_table, options.use_shared_space);
        let remote_path = options.remote_path.take();
        if table_flags >> DICT_TF_POS_ZIP_SSIZE & 15 != 0
            || [&b"zlib"[..], b"lz4"]
                .iter()
                .any(|name| info.compress.eq_ignore_ascii_case(name))
        {
            return Err(HaError::UNSUPPORTED);
        }
        if !encryption_is_none(&info.encrypt_type) {
            let _ = thd.my_error(ER_CANNOT_FIND_KEY_IN_KEYRING, &[]);
            return Err(HaError::UNSUPPORTED);
        }
        get_extra_columns_and_keys(t);
        let comp = table_flags & DICT_TF_COMPACT != 0;
        t.row_format = match table_flags >> DICT_TF_POS_ATOMIC_BLOBS & 1 {
            0 if comp => EnumRowFormat::Compact,
            0 => EnumRowFormat::Redundant,
            _ => EnumRowFormat::Dynamic,
        };
        if t.options.exists("row_type") {
            t.options.set("row_type", t.row_format as u32);
        }
        let table_id = dict_hdr_get_new_table_id().map_err(convert_error)?;
        let mut space = SRV_TMP_SPACE_ID;
        let path = match &remote_path {
            Some(directory) => innodb::fil0path::fil_path_of_table(directory, &space_name),
            None => format!("{name}.ibd"),
        };
        if temporary {
            // It lies in the temporary tablespace, whatever it is told.
        } else if own_file {
            space = new_space_id().map_err(convert_error)?;
            ddl::make_way(thd, &path).map_err(convert_error)?;
            ddl::write_delete_space_log(thd, space, &path).map_err(convert_error)?;
            let size = info.autoextend_size;
            dict_build_tablespace_for_table(space, &space_name, &path, table_flags, size).map_err(convert_error)?;
            if remote_path.is_some() {
                t.se_private_data.set_bool("data_directory", true);
            }
        } else {
            let of = info.tablespace.as_deref().filter(|_| shared).unwrap_or(SYS_SPACE_NAME);
            space = fil_space_get_by_name(of).ok_or(HaError::TABLESPACE_MISSING)?.id;
            let id = match DictionaryClient::acquire_tablespace(thd, of) {
                Ok(Some(ts)) => dd::TablespaceId(ts.id),
                _ => return Err(HaError::TABLESPACE_MISSING),
            };
            t.indexes.iter_mut().for_each(|i| i.tablespace_id = id);
        }
        let made = Self::create_trees(t, table_id, space, comp).and_then(|()| dd_fill_dict_table(t));
        let table = match made {
            Ok(table) => table,
            // The file goes as the log says.
            Err(e) => return Err(convert_error(e)),
        };
        for _ in table.indexes.iter().filter(|index| dict_index_too_big_for_tree(index)) {
            // `trx_is_strict`
            if thd.variables.innodb_strict_mode && thd.sql_command != Sqlcom::Truncate {
                return Err(convert_error_code_to_mysql(
                    dberr_t::DB_TOO_BIG_RECORD,
                    table_flags,
                    thd,
                ));
            }
            let code = HaError::TOO_BIG_ROW.0 as u32;
            thd.push_warning_text(Severity::Warning, code, row_too_big(table_flags).into_bytes());
        }
        *table.state.autoinc.enter() = info.auto_increment_value;
        if t.columns.iter().any(|c| c.is_auto_increment) {
            dd_set_autoinc(&mut t.se_private_data, info.auto_increment_value);
        }
        if own_file {
            let size = info.autoextend_size;
            Self::create_implicit_tablespace(thd, &space_name, &path, space, (table_flags, size), t)
                .map_err(|_| HaError::GENERIC)?;
        }
        dict_sys().add(Arc::new(table));
        if !temporary && let Some(table) = dict_sys().get(table_id) {
            // Nobody misses them: whoever opens the table can make them.
            let _ = dict_stats_empty_table(&table);
        }
        Ok(())
    }

    /// A table of the dictionary itself: its numbers and the places of its trees are the same in every server
    /// (`ha_innobase::get_se_private_data`). They are made with a new data directory, and otherwise only looked for.
    fn create_dd_table(thd: &mut Thd, t: &mut DdTable) -> DbResult<()> {
        // The numbers of tables, indexes and pages that are given away.
        static NEXT: Mutex<(table_id_t, index_id_t, page_no_t)> = Mutex::new((0, 0, 4));
        get_extra_columns_and_keys(t);
        t.row_format = EnumRowFormat::Dynamic;
        let mut next = NEXT.lock();
        next.0 += 1;
        t.se_private_id = next.0;
        if t.columns.first().is_some_and(|c| c.is_auto_increment) {
            dd_set_autoinc(&mut t.se_private_data, 0);
        }
        t.tablespace_id = dd::TablespaceId(DD_DICT_SPACE_ID);
        for c in &mut t.columns {
            c.se_private_data.set("table_id", next.0);
        }
        for (n, ix) in t.indexes.iter_mut().enumerate() {
            ix.tablespace_id = t.tablespace_id;
            if fsp_is_inode_page(next.2) {
                next.2 += 1;
            }
            next.1 += 1;
            if thd.system_thread == ThreadType::DdInitialize {
                let typ = if n == 0 { DICT_CLUSTERED | DICT_UNIQUE } else { 0 };
                let made = (
                    dict_hdr_get_new_index_id()?,
                    dict_create_index_tree(DICT_SPACE_ID, typ, next.1, true)?,
                );
                if made != (next.1, next.2) {
                    return Err(dberr_t::DB_ERROR);
                }
            }
            let p = &mut ix.se_private_data;
            p.set("root", next.2);
            p.set("id", next.1);
            p.set("trx_id", 0);
            p.set("space_id", DICT_SPACE_ID);
            p.set("table_id", next.0);
            next.2 += 1;
        }
        dict_sys().add(Arc::new(dd_fill_dict_table(t)?));
        Ok(())
    }

    /// `row_create_index_for_mysql`, `dd_write_table`: an empty tree for each index, and what the dictionary keeps of it
    fn create_trees(t: &mut DdTable, table_id: table_id_t, space: space_id_t, comp: bool) -> DbResult<()> {
        t.se_private_id = table_id;
        // Who has read before the table was there is told that it is another one (`row_merge_is_index_usable`).
        let trx_id = match space {
            SRV_TMP_SPACE_ID => 0,
            _ => ddl::new_trx_id()?,
        };
        for (n, ix) in t.indexes.iter_mut().enumerate() {
            let id = dict_hdr_get_new_index_id()?;
            let typ = if n == 0 { DICT_CLUSTERED | DICT_UNIQUE } else { 0 };
            let root = dict_create_index_tree(space, typ, id, comp)?;
            let p = &mut ix.se_private_data;
            p.set("id", id);
            p.set("space_id", space);
            p.set("table_id", table_id);
            p.set("root", root);
            p.set("trx_id", trx_id);
        }
        for c in &mut t.columns {
            c.se_private_data.set("table_id", table_id);
        }
        Ok(())
    }

    /// `dd_create_implicit_tablespace`
    fn create_implicit_tablespace(
        thd: &mut Thd,
        name: &str,
        path: &str,
        space: space_id_t,
        (table_flags, autoextend_size): (u32, u64),
        t: &mut DdTable,
    ) -> Result<(), session::Reported> {
        let mut ts = tablespace(space, name, &[path], dict_tf_to_fsp_flags(table_flags), "normal");
        ts.options.set("autoextend_size", autoextend_size);
        ts.files[0].se_private_data.set("id", space);
        let id = DictionaryClient::store(thd, Arc::new(ts))?;
        t.indexes
            .iter_mut()
            .for_each(|i| i.tablespace_id = dd::TablespaceId(id));
        Ok(())
    }

    fn end(
        &self,
        thd: &mut Thd,
        all: bool,
        whole: fn(&mut trx_t) -> DbResult<()>,
        statement: fn(&mut trx_t) -> DbResult<()>,
    ) -> HaResult<()> {
        let whole_transaction = all || !thd.in_multi_stmt_transaction_mode();
        let trx = thd_to_trx(thd);
        lock_unlock_table_autoinc(trx);
        srv_flush_log_at_trx_commit.store(GLOBAL.innodb_flush_log_at_trx_commit.get() as u8, Relaxed);
        if whole_transaction { whole(trx) } else { statement(trx) }.map_err(convert_error)
    }
}

/// `innobase_check_fk_base_col`: a cascade would have to compute a stored column anew.
pub(crate) fn has_fk_on_s_base_col(t: &DdTable, share: &TableShare) -> bool {
    let cascades = |rule| matches!(rule, EnumRule::Cascade | EnumRule::SetNull);
    let columns = |fk: &dd::ForeignKey| fk.elements.iter().map(|e| e.column_opx).collect::<Vec<_>>();
    let fks = t.foreign_keys.iter();
    let of_cascades = fks.filter(|k| cascades(k.update_rule) || cascades(k.delete_rule));
    let of_cascades: Vec<u32> = of_cascades.flat_map(columns).collect();
    let stored = share.fields.iter().filter(|f| f.stored_in_db());
    let mut stored = stored.filter_map(|f| f.gcol_info.as_ref());
    !of_cascades.is_empty() && stored.any(|g| of_cascades.iter().any(|&c| g.base_columns.is_set(c)))
}

/// `Validate_files::validate`: what the dictionary says of a tablespace that the scan has found: its name, which the file does not have.
fn open_tablespace(t: &Tablespace) {
    let p = &t.se_private_data;
    let (Some(id), Some(flags)) = (p.get::<space_id_t>("id"), p.get::<u32>("flags")) else {
        return;
    };
    if t.engine != ENGINE_NAME || matches!(id, TRX_SYS_SPACE | DICT_SPACE_ID | SRV_TMP_SPACE_ID) {
        return;
    }
    if is_undo(id) {
        let state = match p.get_str("state") {
            Some("active") | None => undo_state_t::UNDO_ACTIVE,
            _ => undo_state_t::UNDO_INACTIVE_EXPLICIT,
        };
        undo_set_from_dictionary(id, &t.name, state);
        return;
    }
    let size = t.options.get::<u64>("autoextend_size").unwrap_or(0);
    if !fsp_is_shared_tablespace(flags) && size == 0 {
        // The table opens it.
        return;
    }
    let path = fil_system().get_scanned_filename_by_space_id(id);
    let Some(path) = path.or_else(|| t.files.first().map(|f| f.filename.clone())) else {
        return;
    };
    match fil_ibd_open(id, &t.name, &path) {
        Ok(space) => {
            space.set_name(&t.name);
            space.autoextend_size_in_bytes.store(size, Relaxed);
        }
        Err(e) => log_err!(
            ERROR_LEVEL,
            ER_LOG_PRINTF_MSG,
            &format!("InnoDB: Tablespace {}: {e}", t.name)
        ),
    }
}

/// `predefine_tablespace`, `dd_create_implicit_tablespace`: what the dictionary keeps of a tablespace
fn tablespace(id: space_id_t, name: &str, files: &[&str], flags: u32, state: &str) -> Tablespace {
    let file = |(n, name): (usize, &&str)| TablespaceFile {
        ordinal_position: n as u32 + 1,
        filename: (*name).into(),
        ..Default::default()
    };
    let mut ts = Tablespace {
        name: name.into(),
        engine: ENGINE_NAME.into(),
        files: files.iter().enumerate().map(file).collect(),
        ..Default::default()
    };
    ts.options.set("encryption", "N");
    dd_write_tablespace(&mut ts.se_private_data, id, flags, state);
    ts
}

/// The tablespaces that the engine makes itself: those that the dictionary needs first, and the others
pub fn predefined_tablespaces(cfg: &srv_config_t) -> (Vec<Tablespace>, Vec<Tablespace>) {
    let flags = predefined_flags();
    let (sys_space, tmp_space) = cfg.sys_spaces().expect("they have been parsed before the start");
    let sys_files: Vec<&str> = sys_space.files.iter().map(|f| f.name.as_str()).collect();
    let first = vec![
        tablespace(DICT_SPACE_ID, DICT_SPACE_NAME, &[DICT_SPACE_FILE], flags, "normal"),
        tablespace(TRX_SYS_SPACE, SYS_SPACE_NAME, &sys_files, flags, "normal"),
    ];
    let mut spaces: Vec<space_id_t> = fil_space_ids();
    spaces.retain(|&id| id != TRX_SYS_SPACE && fsp_is_undo_tablespace(id));
    spaces.sort_unstable_by(|a, b| b.cmp(a));
    let undo = spaces.into_iter().map(|id| {
        let num = innodb::trx0sys::undo_id2num(id);
        (id, undo_default_name(num), undo_default_path(num), 0, "active")
    });
    // The bit of temporary tablespaces
    let temporary = (
        SRV_TMP_SPACE_ID,
        "innodb_temporary".into(),
        tmp_space.files[0].path.clone(),
        1 << 12,
        "normal",
    );
    let later = std::iter::once(temporary).chain(undo);
    let later = later.map(|(id, name, file, flags, state)| {
        let mut ts = tablespace(id, &name, &[&file], flags, state);
        ts.options.set("autoextend_size", 0);
        ts.files[0].se_private_data.set("id", id);
        ts
    });
    (first, later.collect())
}

/// `dd_set_autoinc`: the number before the next one. The version tells an older one in `innodb_dynamic_metadata` from it.
pub(crate) fn dd_set_autoinc(p: &mut Properties, autoinc: u64) {
    let version = if p.exists("autoinc") {
        p.get("version").unwrap_or(0) + 1
    } else {
        0u64
    };
    p.set("autoinc", autoinc.saturating_sub(1));
    p.set("version", version);
}

/// The number of the tablespace that is the table's own, if it has one
/// `dict_tf_to_row_format_string`, backwards
pub(crate) fn real_row_type(format: EnumRowFormat) -> RowType {
    match format {
        EnumRowFormat::Redundant => RowType::Redundant,
        EnumRowFormat::Compact => RowType::Compact,
        EnumRowFormat::Compressed => RowType::Compressed,
        _ => RowType::Dynamic,
    }
}

fn implicit_tablespace(t: &DdTable) -> Option<dd::ObjectId> {
    let id = t.indexes.first()?.tablespace_id.0;
    let is_own = id != dd::INVALID_OBJECT_ID && t.tablespace_id.0 == dd::INVALID_OBJECT_ID;
    (is_own && dd_space_id(t) != Some(TRX_SYS_SPACE)).then_some(id)
}

/// `dict_sys_t::s_dd_dict_space_id`: the number of the tablespace `mysql` in the dictionary
const DD_DICT_SPACE_ID: dd::ObjectId = 1;

/// The dictionary is being made or opened, and this is one of its tables.
fn is_dd_table(thd: &Thd, info: &HaCreateInfo) -> bool {
    thd.is_dd_system_thread() && info.tablespace.as_deref() == Some(DICT_SPACE_NAME)
}

/// `fsp_is_inode_page`: every tree takes two entries there and one page for its root, so two pages of entries serve as many trees
/// as one has entries, and stand in even distances.
fn fsp_is_inode_page(page: page_no_t) -> bool {
    let cycle = fsp_seg_inodes_per_page(srv_page_size()) as page_no_t + 2;
    let step = (page - FSP_FIRST_INODE_PAGE_NO) % cycle;
    step == 0 || step == cycle.div_ceil(2)
}

fn dd_table_mut(t: &mut dyn Any) -> HaResult<&mut DdTable> {
    t.downcast_mut().ok_or(HaError::INTERNAL_ERROR)
}

impl Handlerton for InnobaseHton {
    /// `innobase_show_status`
    fn show_status(&self, thd: &mut Thd, stat: HaStatType) -> Vec<(String, String)> {
        if stat != HaStatType::EngineStatus || self.srv.lock().is_none() {
            return Vec::new();
        }
        let now = thd
            .time_zone()
            .gmt_sec_to_TIME(session::my_micro_time() as i64 / 1_000_000);
        let (y, m, d) = (now.year, now.month, now.day);
        let at = format!(
            "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}",
            now.hour, now.minute, now.second
        );
        vec![(String::new(), crate::srv0srv::srv_printf_innodb_monitor(&at))]
    }

    fn name(&self) -> &'static str {
        ENGINE_NAME
    }

    fn comment(&self) -> &'static str {
        "Supports transactions, row-level locking, and foreign keys"
    }

    fn db_type(&self) -> u8 {
        DB_TYPE_INNODB
    }

    fn flags(&self) -> u32 {
        HTON_SUPPORTS_EXTENDED_KEYS
            | HTON_SUPPORTS_FOREIGN_KEYS
            | HTON_SUPPORTS_ATOMIC_DDL
            | HTON_CAN_RECREATE
            | HTON_SUPPORTS_SECONDARY_ENGINE
            | HTON_SUPPORTS_TABLE_ENCRYPTION
            | HTON_SUPPORTS_GENERATED_INVISIBLE_PK
            | HTON_SUPPORTS_BULK_LOAD
    }

    fn can_partition(&self) -> bool {
        true
    }

    fn change_partitions(
        &self,
        thd: &mut Thd,
        name: &str,
        share: &Arc<TableShare>,
        info: &HaCreateInfo,
        old: &dyn Any,
        new: &mut dyn Any,
        drop: &[u32],
        create: &[u32],
    ) -> HaResult<()> {
        let old = old.downcast_ref::<DdTable>().ok_or(HaError::INTERNAL_ERROR)?;
        self.change_leaves(thd, name, share, info, old, dd_table_mut(new)?, drop, create)
    }

    fn exchange_partition(
        &self,
        thd: &mut Thd,
        name: &str,
        swap_name: &str,
        part_id: u32,
        part_table: &mut dyn Any,
        swap_table: &mut dyn Any,
    ) -> HaResult<()> {
        let (part, swap) = two_tables(part_table, swap_table)?;
        self.exchange_leaf(thd, name, swap_name, part_id, part, swap)
    }

    fn create_handler(&self, partitioned: bool) -> Box<dyn Handler> {
        if partitioned {
            return Box::new(HaInnopart::default());
        }
        Box::new(HaInnobase::default())
    }

    fn create_table(
        &self,
        thd: &mut Thd,
        name: &str,
        share: &Arc<TableShare>,
        info: &HaCreateInfo,
        dd_table: &mut dyn Any,
    ) -> HaResult<()> {
        if dd_table.is::<()>() {
            return intrinsic::create(thd, name, share).map(|_| ()).map_err(convert_error);
        }
        let t = dd_table_mut(dd_table)?;
        if !t.partitions.is_empty() {
            return Self::create_partitioned(thd, name, share, info, t);
        }
        Self::create(thd, name, share, info, t)
    }

    fn delete_table(&self, thd: &mut Thd, name: &str, dd_table: &dyn Any) -> HaResult<()> {
        if dd_table.is::<()>() {
            return intrinsic::drop_table(thd, name).map_err(convert_error);
        }
        let t = dd_table.downcast_ref::<DdTable>().ok_or(HaError::INTERNAL_ERROR)?;
        if !t.partitions.is_empty() {
            return Self::for_each_partition(t, |suffix, t| self.delete_table(thd, &(name.to_owned() + suffix), t));
        }
        if let Some(id) = implicit_tablespace(t) {
            DictionaryClient::drop(thd, Kind::Tablespace, id);
        }
        match open_dict_table(t) {
            Ok(table) if table.is_temporary() => dict_drop_table(&table).map_err(convert_error),
            Ok(table) => {
                ddl::write_drop_log(thd, &table);
                let _ = dict_stats_rename_table(&table.name, None);
                Ok(())
            }
            // A file that is gone already needs no dropping.
            Err(dberr_t::DB_TABLESPACE_NOT_FOUND | dberr_t::DB_NOT_FOUND) => Ok(()),
            Err(e) => Err(convert_error(e)),
        }
    }

    fn rename_table(
        &self,
        thd: &mut Thd,
        from: &str,
        to: &str,
        dd_from: &dyn Any,
        dd_to: &mut dyn Any,
    ) -> HaResult<()> {
        let t = dd_from.downcast_ref::<DdTable>().ok_or(HaError::INTERNAL_ERROR)?;
        if !t.partitions.is_empty() {
            return Self::for_each_partition(t, |suffix, t| {
                self.rename_table(
                    thd,
                    &(from.to_owned() + suffix),
                    &(to.to_owned() + suffix),
                    t,
                    &mut *dd_to,
                )
            });
        }
        let table = open_dict_table(t).map_err(convert_error)?;
        let name = fil_path_to_space_name(to);
        // DATA DIRECTORY stays as it is.
        let old_path = fil_space_get(table.space).map(|s| s.path()).unwrap_or_default();
        let directory = old_path.strip_suffix(&format!("/{}.ibd", table.name));
        let path = match directory.filter(|d| *d != "." && table.flags >> DICT_TF_POS_DATA_DIR & 1 != 0) {
            Some(directory) => innodb::fil0path::fil_path_of_table(directory, &name),
            None => format!("{to}.ibd"),
        };
        if !table.is_temporary() && !fsp_is_shared(table.space) {
            ddl::make_way(thd, &path).map_err(convert_error)?;
            ddl::write_rename_log(thd, &table, &path).map_err(convert_error)?;
        }
        dict_rename_table(&table, &name, &path).map_err(convert_error)?;
        if !table.is_temporary() {
            let _ = dict_stats_rename_table(&table.name, Some(&name));
        }
        // `dd_tablespace_rename`
        if let Some(id) = implicit_tablespace(t)
            && let Ok(Some(Object::Tablespace(mut space))) = DictionaryClient::acquire_by_id(thd, Kind::Tablespace, id)
        {
            let new = Arc::make_mut(&mut space);
            new.name = name;
            new.files[0].filename = path;
            DictionaryClient::update(thd, space);
        }
        Ok(())
    }

    /// `innobase_commit`
    fn commit(&self, thd: &mut Thd, all: bool) -> HaResult<()> {
        self.end(thd, all, trx_t::commit, |trx| {
            trx.mark_sql_stat_end();
            Ok(())
        })
    }

    /// `innobase_rollback`
    fn rollback(&self, thd: &mut Thd, all: bool) -> HaResult<()> {
        self.end(thd, all, trx_t::rollback, trx_t::rollback_last_sql_stat)
    }

    /// `innobase_xa_prepare`
    fn prepare(&self, thd: &mut Thd, all: bool) -> HaResult<()> {
        if !all && thd.in_multi_stmt_transaction_mode() {
            thd_to_trx(thd).mark_sql_stat_end();
            return Ok(());
        }
        // `XID::set(my_xid)`
        let mut data = b"MySQLXid".to_vec();
        data.extend_from_slice(&1u32.to_le_bytes());
        data.extend_from_slice(&thd.query_id.to_le_bytes());
        let xid = Xid {
            format_id: 1,
            gtrid_length: data.len(),
            bqual_length: 0,
            data,
        };
        thd_to_trx(thd).prepare(&xid).map_err(convert_error)
    }

    fn prepare_xa(&self, thd: &mut Thd, xid: &XaXid) -> HaResult<()> {
        thd_to_trx(thd).prepare(&to_xid(xid)).map_err(convert_error)
    }

    fn detach_xa(&self, thd: &mut Thd, xid: &XaXid) {
        let session = thd.slot::<innodb_session_t>();
        // What has changed nothing is over.
        if let Some(mut trx) = session.trx.take_if(|t| t.is_rseg_updated()) {
            trx.owner = None;
            self.prepared.lock().push((xid.clone(), trx));
        }
    }

    /// `innobase_commit_by_xid`, `innobase_rollback_by_xid`
    fn second_phase_xa(&self, xid: &XaXid, commits: bool) -> Option<HaResult<()>> {
        let mut prepared = self.prepared.lock();
        let at = prepared.iter().position(|(x, _)| x == xid)?;
        let (_, mut trx) = prepared.remove(at);
        drop(prepared);
        let done = if commits { trx.commit() } else { trx.rollback() };
        Some(done.map_err(convert_error))
    }

    fn recover_xa(&self) -> Vec<XaXid> {
        self.prepared.lock().iter().map(|(x, _)| x.clone()).collect()
    }

    fn savepoint_set(&self, thd: &mut Thd, name: &str) -> HaResult<()> {
        thd_to_trx(thd).savepoint(name, 0).map_err(convert_error)
    }

    fn savepoint_rollback(&self, thd: &mut Thd, name: &str) -> HaResult<()> {
        let r = thd_to_trx(thd).rollback_to_savepoint(name);
        r.map(|_| ()).map_err(convert_error)
    }

    fn savepoint_release(&self, thd: &mut Thd, name: &str) -> HaResult<()> {
        thd_to_trx(thd).release_savepoint(name).map_err(convert_error)
    }

    fn sdi_set(&self, thd: &mut Thd, tablespace: &dyn Any, key: (u32, u64), sdi: Option<&[u8]>) -> HaResult<()> {
        let space = tablespace.downcast_ref::<Tablespace>().ok_or(HaError::INTERNAL_ERROR)?;
        let id = space.se_private_data.get("id").ok_or(HaError::INTERNAL_ERROR)?;
        // `dd_sdi_acquire…`: undo tablespaces and the temporary one have none.
        if fsp_is_system_temporary(id) || id != TRX_SYS_SPACE && fsp_is_undo_tablespace(id) {
            return Ok(());
        }
        dict_sdi_set(id, key, sdi, thd_to_trx(thd)).map_err(convert_error)
    }

    /// `innobase_start_trx_and_assign_read_view`
    fn start_consistent_snapshot(&self, thd: &mut Thd, this: &Arc<dyn Handlerton>) -> HaResult<()> {
        let level = tx_isolation(thd);
        let trx = thd_to_trx(thd);
        trx.start_if_not_started(false).map_err(convert_error)?;
        trx.isolation_level = level;
        if level == REPEATABLE_READ {
            trx.assign_read_view();
        } else {
            let text = "InnoDB: WITH CONSISTENT SNAPSHOT was ignored because this phrase can only be used with REPEATABLE \
                        READ isolation level.";
            thd.push_warning_text(Severity::Warning, HaError::UNSUPPORTED.0 as u32, text.into());
        }
        register_trx(thd, this);
        Ok(())
    }

    fn savepoint_rollback_can_release_mdl(&self, thd: &mut Thd) -> bool {
        lock_number_of(&thd_to_trx(thd).shared).0 == 0
    }

    /// `innobase_close_connection`
    fn close_connection(&self, thd: &mut Thd) {
        // The session is over: there is nobody to tell.
        if let Some(mut trx) = thd.take_slot::<innodb_session_t>().trx {
            let _ = trx.rollback();
        }
    }

    fn check_if_supported_inplace_alter(
        &self,
        thd: &mut Thd,
        info: &mut AlterInplaceInfo,
        old: &dyn Any,
        new: &dyn Any,
    ) -> AlterInplaceResult {
        match (old.downcast_ref(), new.downcast_ref()) {
            (Some(old), Some(new)) => handler0alter::check_if_supported_inplace_alter(thd, info, old, new),
            _ => AlterInplaceResult::NotSupported,
        }
    }

    fn inplace_alter_table(
        &self,
        thd: &mut Thd,
        info: &AlterInplaceInfo,
        old: &dyn Any,
        new: &mut dyn Any,
    ) -> HaResult<()> {
        let old = old.downcast_ref().ok_or(HaError::INTERNAL_ERROR)?;
        handler0alter::inplace_alter_table(thd, info, old, dd_table_mut(new)?)
    }

    fn discard_or_import_tablespace(
        &self,
        thd: &mut Thd,
        _name: &str,
        dd_table: &mut dyn Any,
        discard: bool,
        partitions: &[u32],
    ) -> HaResult<()> {
        let t = dd_table_mut(dd_table)?;
        if t.partitions.is_empty() {
            return discard_or_import(thd, t, discard);
        }
        Self::change_leaf_tables(t, partitions, |leaf| discard_or_import(thd, leaf, discard))
    }

    fn has_tablespaces(&self) -> bool {
        true
    }

    fn is_valid_tablespace_name(&self, thd: &mut Thd, command: TsCommand, name: &str) -> bool {
        is_valid_tablespace_name(thd, command, name)
    }

    fn tablespace_statistics(&self, name: &str, tablespace: &dyn Any) -> Option<HaTablespaceStatistics> {
        innobase_get_tablespace_statistics(name, tablespace.downcast_ref()?)
    }

    fn tablespace_filename_ext(&self) -> &'static str {
        ".ibd"
    }

    fn alter_tablespace(
        &self,
        thd: &mut Thd,
        info: &AlterTablespace,
        old: Option<&dyn Any>,
        new: Option<&mut dyn Any>,
    ) -> HaResult<()> {
        let (old, new) = (old.and_then(|o| o.downcast_ref()), new.and_then(|n| n.downcast_mut()));
        innobase_alter_tablespace(thd, info, old, new)
    }

    fn recover_dictionary(&self) -> HaResult<()> {
        let mut srv = self.srv.lock();
        srv.as_mut()
            .map_or(Ok(()), srv_t::rollback_dictionary)
            .map_err(convert_error)
    }

    fn ddl_commits(&self, dd_thd: &mut Thd, of: u32) -> HaResult<()> {
        ddl::write_pending(thd_to_trx(dd_thd), of.into()).map_err(convert_error)
    }

    /// `innobase_post_ddl`
    fn post_ddl(&self, thd: &mut Thd, committed: bool) {
        if let Err(e) = ddl::post_ddl(thd.shared.thread_id.into(), committed) {
            log_err!(ERROR_LEVEL, ER_LOG_PRINTF_MSG, &format!("InnoDB: DDL log: {e}"));
        }
    }

    fn flush_logs(&self) -> HaResult<()> {
        innodb::log0log::log_sys().flush_to_disk();
        Ok(())
    }
}

/// `innobase_index_name_is_reserved`
pub(crate) fn check_index_names(thd: &mut Thd, t: &DdTable) -> HaResult<()> {
    let is_reserved = |i: &dd::Index| !i.hidden && i.name.eq_ignore_ascii_case(innobase_index_reserve_name);
    if !t.indexes.iter().any(is_reserved) {
        return Ok(());
    }
    let text = format!(
        "Cannot Create Index with name '{innobase_index_reserve_name}'. The name is reserved for the system default primary index."
    );
    thd.push_warning_text(Severity::Warning, ER_WRONG_NAME_FOR_INDEX, text.into_bytes());
    let _ = thd.my_error(ER_WRONG_NAME_FOR_INDEX, &[innobase_index_reserve_name.into()]);
    Err(HaError::GENERIC)
}

/// `fts_is_aux_table_name`: `fts_`, the number of a table, and what the table is for, or the number of an index and its part.
fn is_aux_table_name(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    let Some(rest) = name.strip_prefix("fts_").or_else(|| name.strip_prefix("FTS_")) else {
        return false;
    };
    let is_number = |s: &str| s.bytes().next().is_some_and(|c| c.is_ascii_hexdigit());
    let Some((table, rest)) = rest.split_once('_').filter(|(table, _)| is_number(table)) else {
        return false;
    };
    let common = [
        "being_deleted",
        "being_deleted_cache",
        "config",
        "deleted",
        "deleted_cache",
    ];
    let is_common = |c: &&str| rest == *c || rest == c.to_ascii_uppercase();
    let is_obsolete = ["added", "stopwords"].iter().any(|o| rest.eq_ignore_ascii_case(o));
    let of_index = rest.split_once('_').filter(|(index, _)| is_number(index));
    let parts = [
        "index_1", "index_2", "index_3", "index_4", "index_5", "index_6", "doc_id",
    ];
    let is_part = |part: &str| parts.iter().any(|p| part == *p || part == p.to_ascii_uppercase());
    name.len() > 20
        && !table.is_empty()
        && (common.iter().any(is_common) || is_obsolete || of_index.is_some_and(|(_, part)| is_part(part)))
}
