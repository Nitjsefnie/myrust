// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/handler/ha_innodb.cc (innobase_hton and its functions).

//! The engine as a whole: start and end, tables made and dropped, statements and transactions of sessions.

use crate::create_info::{
    FILE_PER_TABLE, create_table_info_t, is_shared_tablespace, known_directories, undo_directory,
    validate_tablespace_name,
};
use crate::ddl;
use crate::dict0dd::*;
use crate::ha_innodb::*;
use crate::ha_innopart::{HaInnopart, leaf_partitions, open_table_or_partition, space_name, two_tables};
use crate::handler0alter;
use crate::intrinsic;
use crate::tablespace;
use dd::cache::{Object, dictionary};
use dd::{
    DictionaryClient, EnumIndexType, EnumRowFormat, EnumRule, Kind, Properties, Table as DdTable, Tablespace,
    TablespaceFile,
};
use error_log::{ERROR_LEVEL, INFORMATION_LEVEL, log_err, log_message};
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
use innodb::fsp0fsp::*;
use innodb::fsp0types::*;
use innodb::lock0lock::*;
use innodb::os0file::{ib_log, os_is_o_direct_supported, srv_unix_file_flush_method_set, srv_unix_flush_t};
use innodb::page0zip::*;
use innodb::row0mysql::{MODIFICATIONS_NOT_ALLOWED_MSG_FORCE_RECOVERY, row_rollback_on_timeout};
use innodb::srv0srv::*;
use innodb::srv0start::*;
use innodb::trx0purge::purge_sys;
use innodb::trx0trx::*;
use innodb::trx0undo::Xid;
use innodb::univ::*;
use parking_lot::Mutex;
use session::sql_command::Sqlcom;
use session::sys_var_names::INNODB_FLUSH_METHOD_NAMES;
use session::sys_vars_hooks::{register_pre_update, register_update};
use session::system_variables::{VariableSource, find_definition};
use session::{GLOBAL, KilledState, Reported, Severity, Slot, Thd, ThdShared, ThreadType};
use std::any::Any;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;

pub(crate) const ENGINE_NAME: &str = "InnoDB";

/// `innodb_init_params`: what the options say, for the data directory that is the current one
pub fn innodb_init_params() -> srv_config_t {
    let mut cfg = srv_config_t::new(".");
    cfg.directories = known_directories();
    if let Some(dir) = undo_directory() {
        cfg.undo_directory = dir;
    }
    cfg.buffer_pool_size = GLOBAL.innodb_buffer_pool_size.get() as usize;
    cfg.redo_log_capacity = GLOBAL.innodb_redo_log_capacity.get();
    // OFF and `DETECT_ONLY` write no copies.
    cfg.doublewrite = matches!(GLOBAL.innodb_doublewrite.get(), 1 | 3 | 5);
    srv_set_modes(GLOBAL.innodb_read_only.get(), GLOBAL.innodb_force_recovery.get() as u32);
    if srv_read_only_mode() {
        GLOBAL.innodb_read_only.set(true);
        let text = "Started in read only mode";
        log_message(INFORMATION_LEVEL, ER_IB_MSG_540, "InnoDB", &[text.into()]);
        // There is no write except to intrinsic tables.
        cfg.doublewrite = false;
    }
    register_pre_update("innodb_redo_log_capacity", |thd, _| {
        if srv_read_only_mode() {
            return Err(thd.my_error(
                ER_CANT_CHANGE_SYS_VAR_IN_READ_ONLY_MODE,
                &["innodb-redo-log-capacity".into()],
            ));
        }
        Ok(())
    });
    row_rollback_on_timeout.store(GLOBAL.innodb_rollback_on_timeout.get(), Relaxed);
    innobase_deadlock_detect.store(GLOBAL.innodb_deadlock_detect.get(), Relaxed);
    register_update("innobase_deadlock_detect_update", |_, _, _| {
        innobase_deadlock_detect.store(GLOBAL.innodb_deadlock_detect.get(), Relaxed);
        Ok(())
    });
    cfg.rollback_segments = GLOBAL.innodb_rollback_segments.get() as usize;
    crate::tablespace::init_undo_variables();
    sys_tablespace_auto_extend_increment.store(GLOBAL.innodb_autoextend_increment.get() as u32, Relaxed);
    init_compression_variables();
    register_update("innodb_autoextend_increment", |_, _, _| {
        sys_tablespace_auto_extend_increment.store(GLOBAL.innodb_autoextend_increment.get() as u32, Relaxed);
        Ok(())
    });
    let var = find_definition("innodb_flush_method");
    if var.is_some_and(|v| v.state().source == VariableSource::Compiled) && os_is_o_direct_supported(&cfg.datadir) {
        GLOBAL.innodb_flush_method.set(srv_unix_flush_t::O_DIRECT as u64);
    }
    let method = GLOBAL.innodb_flush_method.get();
    srv_unix_file_flush_method_set(method as u8);
    let name = INNODB_FLUSH_METHOD_NAMES[method as usize];
    log_message(
        INFORMATION_LEVEL,
        ER_IB_MSG_INNODB_FLUSH_METHOD,
        "InnoDB",
        &[name.into()],
    );
    cfg
}

/// `innodb_compression_level` and what else says how pages are compressed. `innodb_log_compressed_pages` is taken as ON: without the
/// pages in the log, MySQL's recovery would have to compress them as well as they were here.
fn init_compression_variables() {
    fn read() {
        page_zip_level.store(GLOBAL.innodb_compression_level.get(), Relaxed);
        zip_failure_threshold_pct.store(GLOBAL.innodb_compression_failure_threshold_pct.get(), Relaxed);
        zip_pad_max.store(GLOBAL.innodb_compression_pad_pct_max.get(), Relaxed);
    }
    read();
    for name in [
        "innodb_compression_level",
        "innodb_compression_failure_threshold_pct",
        "innodb_compression_pad_pct_max",
    ] {
        register_update(name, |_, _, _| {
            read();
            Ok(())
        });
    }
    srv_cmp_per_index_enabled.store(GLOBAL.innodb_cmp_per_index_enabled.get(), Relaxed);
    register_update("innodb_cmp_per_index_update", |_, _, _| {
        let on = GLOBAL.innodb_cmp_per_index_enabled.get();
        if on && !srv_cmp_per_index_enabled.swap(on, Relaxed) {
            page_zip_stat_per_index.lock().clear();
        }
        srv_cmp_per_index_enabled.store(on, Relaxed);
        Ok(())
    });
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

/// Opens the file of a tablespace, which is at `path` if the start has not found it elsewhere.
pub(crate) fn open_tablespace(id: space_id_t, path: &str, space: Option<&Tablespace>) -> DbResult<Arc<fil_space_t>> {
    let found = fil_system().get_scanned_filename_by_space_id(id);
    let path = found.as_deref().unwrap_or(path);
    // Only that of one table is named after its file.
    let name = match space.filter(|space| !space.name.contains('/')) {
        Some(space) => space.name.clone(),
        None => fil_path_to_space_name(path),
    };
    let opened = fil_ibd_open(id, &name, path)?;
    if let Some(space) = space {
        fil_set_autoextend_size(id, space.options.get("autoextend_size").unwrap_or(0));
    }
    Ok(opened)
}

/// `ER_INNODB_COMPRESSION_FAILURE`, where the file system cannot make a hole in a file, or none as small as needed
fn compression_failure(thd: &mut Thd) -> HaError {
    let why = "Punch hole not supported by the filesystem or the tablespace page size is not large enough.";
    let _ = thd.my_error(ER_INNODB_COMPRESSION_FAILURE, &[why.into()]);
    HaError(-1)
}

/// `dict_set_compression`, as opening the table does it: what the file system cannot do is no error.
pub(crate) fn dict_set_compression(table: &dict_table_t, t: &DdTable) {
    if table.is_file_per_table() && !table.is_temporary() && table.zip_ssize() == 0 {
        let _ = fil_set_compression(
            table.space,
            t.options.get_str("compress").unwrap_or_default().as_bytes(),
        );
    }
}

/// `dd_open_table`: the table as InnoDB works with it, and its file
pub(crate) fn open_dict_table(t: &DdTable) -> DbResult<Arc<dict_table_t>> {
    if let Some(d) = dict_sys().get(t.se_private_id) {
        return Ok(d);
    }
    let d = Arc::new(dd_fill_dict_table(t)?);
    if d.space != TRX_SYS_SPACE && !fsp_is_system_temporary(d.space) {
        let id = t.indexes.first().map(|i| i.tablespace_id.0);
        let space = id.and_then(|id| dictionary().get(Kind::Tablespace, id).ok().flatten());
        let space = match &space {
            Some(Object::Tablespace(space)) => Some(&**space),
            _ => None,
        };
        let shared = space.filter(|_| t.tablespace_id.0 != dd::INVALID_OBJECT_ID);
        let path = match shared.and_then(|space| space.files.first()) {
            Some(file) => file.filename.clone(),
            None => format!("./{}.ibd", d.name),
        };
        open_tablespace(d.space, &path, space)?;
        dict_set_compression(&d, t);
    }
    dict_sys().add(d);
    dict_sys().get(t.se_private_id).ok_or(dberr_t::DB_TABLE_NOT_FOUND)
}

/// `MYSQL_XID_PREFIX`: the server has named the transaction itself.
const MYSQL_XID_PREFIX: &[u8] = b"MySQLXid";

/// `XID::set(my_xid)`: the prefix, the number of the server in 8 bytes, that of the transaction
fn server_xid(server_id: u64, number: u64) -> Xid {
    let data = [MYSQL_XID_PREFIX, &server_id.to_le_bytes(), &number.to_le_bytes()].concat();
    Xid {
        format_id: 1,
        gtrid_length: data.len(),
        bqual_length: 0,
        data,
    }
}

/// `XID::get_my_xid`; the place on the page is longer than the XID.
fn server_xid_number(x: &Xid) -> Option<u64> {
    let (own, number) = x.data.get(..24)?.split_at(16);
    let is_own = x.gtrid_length == 24 && x.bqual_length == 0 && own.starts_with(MYSQL_XID_PREFIX);
    is_own.then_some(u64::from_le_bytes(number.try_into().ok()?))
}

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

/// An R-tree on a globe is not ported.
pub(crate) fn refuse_geographic_rtrees(thd: &mut Thd, t: &DdTable) -> HaResult<()> {
    if t.indexes.iter().any(|i| rtr_srs(t, i).is_some_and(|s| s.is_geographic)) {
        let what = "SPATIAL indexes of geographic spatial reference systems";
        let _ = thd.my_error(ER_NOT_SUPPORTED_YET, &[what.into()]);
        return Err(HaError::GENERIC);
    }
    Ok(())
}

/// A key part of an index on the members of a JSON array
pub(crate) fn is_array(t: &DdTable, e: &dd::IndexElement) -> bool {
    t.columns[e.column_opx as usize].options.get_bool("is_array") == Some(true)
}

impl InnobaseHton {
    /// `innobase_init`, `innobase_ddse_dict_init`: opens the files, or makes them, and applies the redo log.
    pub fn start(cfg: &srv_config_t) -> DbResult<Arc<InnobaseHton>> {
        let srv = srv_start(cfg)?;
        if srv_read_only_mode() || srv_force_recovery() > 0 {
            crate::tablespace::show_rollback_segments();
        }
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
    ) -> DbResult<()> {
        crate::vcol::init();
        let find = Arc::new(find);
        let found = find.clone();
        dict_sys().set_loader(Some(Box::new(move |id| {
            found(id).map(|t| open_table_or_partition(&t, id)).transpose()
        })));
        let keep = |srv: &mut srv_t, trx: trx_t, table_id| {
            let name = find(table_id).map_or(format!("number {table_id}"), |t| format!("{}.{}", t.schema_ref, t.name));
            let text = format!(
                "InnoDB: a transaction that was open when the server ended has changed the table {name}. This server cannot undo \
                 that, because of an index or a format of the table. The transaction stays as it is, with its locks, until MySQL \
                 starts on this data directory and rolls it back."
            );
            log_err!(ERROR_LEVEL, ER_LOG_PRINTF_MSG, &text);
            srv.keep(trx);
        };
        let mut srv = self.srv.lock();
        let Some(srv) = &mut *srv else { return Ok(()) };
        crate::tablespace::boot_undo_tablespaces()?;
        dict_persist_load(&srv.recovery.metadata)?;
        let (prepared, stuck) = srv.rollback_recovered(cfg)?;
        for stuck in stuck {
            keep(srv, stuck.trx, stuck.table_id);
        }
        for mut trx in prepared {
            match trx
                .xid()
                .filter(|x| !x.data.starts_with(MYSQL_XID_PREFIX))
                .map(from_xid)
            {
                Some(xid) => self.prepared.lock().push((xid, Box::new(trx))),
                // What the server itself has prepared is as the binary log has it.
                None => match trx.xid().and_then(server_xid_number) {
                    Some(n) if COMMITTED_XIDS.get().is_some_and(|all| all.contains(&n)) => trx.commit()?,
                    _ => match trx.table_not_undoable()? {
                        Some(table_id) => keep(srv, trx, table_id),
                        None => trx.rollback()?,
                    },
                },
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
        let purges = !srv_read_only_mode() && srv_force_recovery() < SRV_FORCE_NO_BACKGROUND;
        if GLOBAL.innodb_fast_shutdown.get() == 0 && purges {
            purge_sys().in_shutdown.store(true, Relaxed);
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
        let unsupported =
            !t.partitions.is_empty() || t.indexes.iter().any(|i| i.elements.iter().any(|e| is_array(t, e)));
        if unsupported {
            return Err(HaError::UNSUPPORTED);
        }
        refuse_geographic_rtrees(thd, t).map_err(|_| HaError(-1))?;
        if is_aux_table_name(name) {
            let name = name.trim_start_matches("./");
            let text = format!("Invalid table name. `{name}` has the form of an FTS auxiliary table name").into_bytes();
            thd.push_warning_text(Severity::Warning, ER_WRONG_TABLE_NAME, text);
            return Err(HaError::WRONG_TABLE_NAME);
        }
        check_index_names(thd, t)?;
        let of_dictionary = is_dd_table(thd, info);
        let mut made_row_format = None;
        if !of_dictionary {
            let mut options = create_table_info_t::new(thd, info, false);
            let made = if info.options_checked {
                options.row_format_of(share)
            } else {
                options.prepare_create_table(name, t, share)?
            };
            if t.indexes.iter().any(|i| i.type_ == EnumIndexType::Fulltext) {
                return Err(HaError::UNSUPPORTED);
            }
            made_row_format = Some(made);
        }
        if has_fk_on_s_base_col(t, share) {
            return Err(convert_error(dberr_t::DB_NO_FK_ON_S_BASE_COL));
        }
        let Some(row_format) = made_row_format else {
            return Self::create_dd_table(thd, t).map_err(convert_error);
        };
        get_extra_columns_and_keys(t);
        t.row_format = row_format;
        let comp = t.row_format != EnumRowFormat::Redundant;
        let table_flags = dict_tf_of(t);
        check_index_col_length(t, table_flags).map_err(|e| {
            let _ = convert_error_code_to_mysql(e, table_flags, thd);
            HaError(-1)
        })?;
        let temporary = info.is_temporary();
        let table_id = dict_hdr_get_new_table_id().map_err(convert_error)?;
        let shared = match temporary {
            true => None,
            false => shared_space_of(thd, info, t)?,
        };
        let mut space = shared.unwrap_or(SRV_TMP_SPACE_ID);
        if shared.is_some() {
            t.indexes.iter_mut().for_each(|i| i.tablespace_id = t.tablespace_id);
        } else if !temporary {
            space = new_space_id().map_err(convert_error)?;
            let path = format!("{name}.ibd");
            let space_name = fil_path_to_space_name(&path);
            ddl::make_way(thd, &path).map_err(convert_error)?;
            ddl::write_delete_space_log(thd, space, &path).map_err(convert_error)?;
            let flags = dict_tf_to_fsp_flags(table_flags);
            dict_build_tablespace(space, &space_name, &path, flags, info.autoextend_size).map_err(convert_error)?;
            // `row_create_table_for_mysql`; that it cannot have both the handler has said.
            if fil_set_compression(space, &info.compress) == Err(dberr_t::DB_IO_NO_PUNCH_HOLE_FS) {
                return Err(compression_failure(thd));
            }
        }
        Self::create_trees(t, table_id, space, comp).map_err(convert_error)?;
        if shared.is_some() {
            // Else the file goes, if the statement fails.
            for i in &t.indexes {
                let p = &i.se_private_data;
                if let (Some(root), Some(id)) = (p.get("root"), p.get("id")) {
                    ddl::write_free_tree_log(thd, space, root, id).map_err(convert_error)?;
                }
            }
        }
        // Only when it is opened again does a table without the option look like one that names `innodb_system`.
        let not_named = shared == Some(TRX_SYS_SPACE) && !is_shared_tablespace(info.tablespace.as_deref());
        let tablespace_id = t.tablespace_id;
        if not_named {
            t.tablespace_id = dd::TablespaceId::default();
        }
        let made = dd_fill_dict_table(t);
        t.tablespace_id = tablespace_id;
        let table = made.map_err(convert_error)?;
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
        // `dd_set_table_options`: what the table did not get is not kept.
        if !temporary {
            if row_format != EnumRowFormat::Compressed {
                t.options.set("key_block_size", 0);
                t.indexes.iter_mut().for_each(|i| i.options.remove("block_size"));
            } else if t.options.get("key_block_size") != Some(0u32) {
                t.options.set("key_block_size", 512 << table.zip_ssize() >> 10);
            }
            if t.options.exists("row_type") {
                t.options.set("row_type", row_format as u32);
            }
        }
        *table.state.autoinc.enter() = info.auto_increment_value;
        if t.columns.iter().any(|c| c.is_auto_increment) {
            dd_set_autoinc(&mut t.se_private_data, info.auto_increment_value);
        }
        if !temporary && shared.is_none() {
            Self::create_implicit_tablespace(thd, name, space, table_flags, info.autoextend_size, t)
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
        for ix in &mut t.indexes {
            let p = &mut ix.se_private_data;
            p.set("id", dict_hdr_get_new_index_id()?);
            p.set("space_id", space);
            p.set("table_id", table_id);
            p.set("root", FIL_NULL);
            p.set("trx_id", trx_id);
        }
        // An empty page of a compressed table tells already what fields its records have.
        let def = match t.row_format {
            EnumRowFormat::Compressed => Some(dd_fill_dict_table(t)?),
            _ => None,
        };
        for (n, ix) in t.indexes.iter_mut().enumerate() {
            let id = ix.se_private_data.get("id").ok_or(dberr_t::DB_CORRUPTION)?;
            let typ = match ix.type_ {
                _ if n == 0 => DICT_CLUSTERED | DICT_UNIQUE,
                EnumIndexType::Spatial => DICT_SPATIAL,
                _ => 0,
            };
            let index = def.as_ref().and_then(|def| def.indexes.iter().find(|i| i.id == id));
            let root = dict_create_index_tree_for(space, typ, id, comp, index.map(|i| &**i))?;
            ix.se_private_data.set("root", root);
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
        space: space_id_t,
        table_flags: u32,
        autoextend_size: u64,
        t: &mut DdTable,
    ) -> Result<(), session::Reported> {
        let path = format!("{name}.ibd");
        let mut ts = tablespace(
            space,
            &space_name(&path),
            &path,
            dict_tf_to_fsp_flags(table_flags),
            "normal",
        );
        ts.options.set("autoextend_size", autoextend_size);
        fil_set_autoextend_size(space, autoextend_size);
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

/// `predefine_tablespace`, `dd_create_implicit_tablespace`: what the dictionary keeps of a tablespace
fn tablespace(id: space_id_t, name: &str, file: &str, flags: u32, state: &str) -> Tablespace {
    let mut ts = Tablespace {
        name: name.into(),
        engine: ENGINE_NAME.into(),
        files: vec![TablespaceFile {
            ordinal_position: 1,
            filename: file.into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    ts.options.set("encryption", "N");
    dd_write_tablespace(&mut ts.se_private_data, id, flags, state);
    ts
}

/// `dd_write_tablespace`
pub(crate) fn dd_write_tablespace(p: &mut Properties, id: space_id_t, flags: u32, state: &str) {
    p.set("flags", flags);
    p.set("id", id);
    p.set("server_version", dd::sdi::MYSQL_VERSION_ID);
    p.set("space_version", 1);
    p.set("state", state);
}

/// `dict_hdr_get_new_id` of a tablespace, past all whose files are there
pub(crate) fn new_space_id() -> DbResult<space_id_t> {
    let known = fil_space_ids().into_iter().chain(fil_system().scanned_ids());
    let used = known.filter(|&id| id < DICT_MIN_UNDO_SPACE_ID).max().unwrap_or(0);
    dict_hdr_get_new_space_id(used)
}

/// The tablespaces that the engine makes itself: those that the dictionary needs first, and the others
pub fn predefined_tablespaces(cfg: &srv_config_t) -> (Vec<Tablespace>, Vec<Tablespace>) {
    let flags = predefined_flags();
    let first = vec![
        tablespace(DICT_SPACE_ID, DICT_SPACE_NAME, DICT_SPACE_FILE, flags, "normal"),
        tablespace(TRX_SYS_SPACE, "innodb_system", &cfg.data_files[0], flags, "normal"),
    ];
    let undo = innodb::undo::undo_spaces().all().into_iter();
    let undo = undo.map(|(id, name, file, _)| (id, name, file, 0, "active"));
    // The bit of temporary tablespaces
    let temporary = (
        SRV_TMP_SPACE_ID,
        "innodb_temporary".into(),
        "./ibtmp1".into(),
        1 << 12,
        "normal",
    );
    let later = std::iter::once(temporary).chain(undo);
    let later = later.map(|(id, name, file, flags, state)| {
        let mut ts = tablespace(id, &name, &file, flags, state);
        ts.options.set("autoextend_size", 0);
        ts.files[0].se_private_data.set("id", id);
        ts
    });
    (first, later.collect())
}

fn innobase_get_tablespace_statistics(
    thd: &mut Thd,
    name: &str,
    file_name: &str,
    se_private_data: Option<&Properties>,
) -> Result<HaTablespaceStatistics, Reported> {
    let missing = |thd: &mut Thd| thd.my_error(ER_TABLESPACE_MISSING, &[name.into()]);
    let Some(id) = se_private_data.and_then(|p| p.get::<space_id_t>("id")) else {
        return Err(missing(thd));
    };
    let dd = DictionaryClient::acquire_tablespace(thd, name)?;
    let space = match fil_space_acquire(id) {
        // MySQL has opened all files at the start.
        Err(dberr_t::DB_TABLESPACE_NOT_FOUND) => open_tablespace(id, file_name, dd.as_deref()),
        space => space,
    };
    let Ok(space) = space else { return Err(missing(thd)) };
    let page_size = space.page_size();
    let bytes = |pages: page_no_t| u64::from(pages) * page_size.physical as u64;
    let extent = fsp_extent_size(page_size.logical);
    // The dictionary may know those of the server without their directory.
    let by_base_name = id == TRX_SYS_SPACE || fsp_is_system_temporary(id);
    let normalized = |path: &str| -> String {
        let start = if by_base_name {
            path.rfind('/').map_or(0, |i| i + 1)
        } else {
            0
        };
        let path = &path[start..];
        path.strip_prefix("./").unwrap_or(path).into()
    };
    let files = space.files();
    let wanted = normalized(file_name);
    let file = files.iter().find(|f| normalized(&f.name()) == wanted);
    let Some(file) = file.or(files.first().filter(|_| files.len() == 1)) else {
        return Err(missing(thd));
    };
    let is_undo = id != TRX_SYS_SPACE && fsp_is_undo_tablespace(id);
    // Recovery opens files without the dictionary.
    let autoextend_size = match space.autoextend_size_in_bytes.load(Relaxed) {
        0 => dd.and_then(|d| d.options.get("autoextend_size")).unwrap_or(0),
        size => size,
    };
    let extend_pages = match () {
        () if by_base_name => get_autoextend_increment(),
        () if is_undo => space.undo_extend.load(Relaxed),
        () if autoextend_size > 0 => (autoextend_size / page_size.physical as u64) as page_no_t,
        () => fsp_get_pages_to_extend_ibd(page_size, file.size()),
    };
    Ok(HaTablespaceStatistics {
        id: id.into(),
        type_: match space.purpose {
            FIL_TYPE_TEMPORARY => "TEMPORARY",
            FIL_TYPE_TABLESPACE if is_undo => "UNDO LOG",
            _ => "TABLESPACE",
        },
        free_extents: space.free_len.load(Relaxed).into(),
        total_extents: (space.size_in_header.load(Relaxed) / extent).into(),
        extent_size: bytes(extent),
        initial_size: bytes(file.init_size),
        maximum_size: u64::MAX,
        autoextend_size: bytes(extend_pages),
        data_free: fsp_get_available_space_in_free_extents(&space) * 1024,
        status: if space.purpose == FIL_TYPE_IMPORT {
            "IMPORTING"
        } else {
            "NORMAL"
        },
    })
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

/// `validate_autoextend_size_value`
pub(crate) fn validate_autoextend_size_value(thd: &mut Thd, size: u64) -> Result<(), session::Reported> {
    const MIB: u64 = 1 << 20;
    // `FSP_FREE_ADD` extents, `FSP_MAX_AUTOEXTEND_SIZE`
    let (least, most) = (4 * MIB, 4096 * MIB);
    if !(least..=most).contains(&size) {
        let args = [(least / MIB).into(), (most / MIB).into()];
        return Err(thd.my_error(ER_INNODB_AUTOEXTEND_SIZE_OUT_OF_RANGE, &args));
    }
    if !size.is_multiple_of(least) {
        return Err(thd.my_error(ER_INNODB_INVALID_AUTOEXTEND_SIZE_VALUE, &[(least / MIB).into()]));
    }
    Ok(())
}

/// `dd_implicit_alter_tablespace`
fn alter_autoextend_size(thd: &mut Thd, t: &DdTable, size: u64) -> Result<(), session::Reported> {
    if size > 0 {
        validate_autoextend_size_value(thd, size)?;
    }
    let of = |indexes: &[dd::PartitionIndex]| indexes.first().map(|i| i.tablespace_id.0);
    let parts = leaf_partitions(t).into_iter();
    let spaces: Vec<_> = match t.partitions.is_empty() {
        true => implicit_tablespace(t).into_iter().collect(),
        false => parts
            .filter_map(|(part, sub)| of(&sub.unwrap_or(part).indexes))
            .collect(),
    };
    for id in spaces {
        if let Some(Object::Tablespace(mut space)) = DictionaryClient::acquire_by_id(thd, Kind::Tablespace, id)? {
            Arc::make_mut(&mut space).options.set("autoextend_size", size);
            if let Some(id) = space.se_private_data.get("id") {
                fil_set_autoextend_size(id, size);
            }
            DictionaryClient::update(thd, space);
        }
    }
    Ok(())
}

/// The number of the tablespace that is the table's own, if it has one
fn implicit_tablespace(t: &DdTable) -> Option<dd::ObjectId> {
    let id = t.indexes.first()?.tablespace_id.0;
    (id != dd::INVALID_OBJECT_ID && t.tablespace_id.0 == dd::INVALID_OBJECT_ID).then_some(id)
}

/// `dict_sys_t::s_dd_dict_space_id`, `s_dd_sys_space_id`: the numbers of the tablespaces `mysql` and `innodb_system` in the dictionary
const DD_DICT_SPACE_ID: dd::ObjectId = 1;
const DD_SYS_SPACE_ID: dd::ObjectId = 2;

/// `create_table_info_t::create_table_update_global_dd`: the tablespace that a new table shares with others, because the statement
/// names it or because tables get no file of their own. `None`: the table gets one.
fn shared_space_of(thd: &mut Thd, info: &HaCreateInfo, t: &mut DdTable) -> HaResult<Option<space_id_t>> {
    let own_file = GLOBAL.innodb_file_per_table.get() || info.tablespace.as_deref() == Some(FILE_PER_TABLE);
    if t.tablespace_id.0 == dd::INVALID_OBJECT_ID {
        if own_file {
            return Ok(None);
        }
        t.tablespace_id = dd::TablespaceId(DD_SYS_SPACE_ID);
    }
    match t.tablespace_id.0 {
        DD_DICT_SPACE_ID => return Ok(Some(DICT_SPACE_ID)),
        DD_SYS_SPACE_ID => return Ok(Some(TRX_SYS_SPACE)),
        id => {
            let found = DictionaryClient::acquire_by_id(thd, Kind::Tablespace, id).map_err(|_| HaError::GENERIC)?;
            if let Some(Object::Tablespace(space)) = found
                && let Some(id) = space.se_private_data.get("id")
                && open_tablespace(id, space.files.first().map_or("", |f| &f.filename), Some(&space)).is_ok()
            {
                return Ok(Some(id));
            }
        }
    }
    let _ = thd.my_error(ER_TABLESPACE_MISSING, &[(&t.name).into()]);
    Err(HaError::TABLESPACE_MISSING)
}

/// The dictionary is being made or opened, and this is one of its tables.
fn is_dd_table(thd: &Thd, info: &HaCreateInfo) -> bool {
    thd.is_dd_system_thread() && info.tablespace.as_deref() == Some(DICT_SPACE_NAME)
}

/// `fsp_is_inode_page`: every tree takes two entries there and one page for its root, so two pages of entries serve as many trees
/// as one has entries, and stand in even distances.
fn fsp_is_inode_page(page: page_no_t) -> bool {
    let cycle = fsp_seg_inodes_per_page(page_size_t::uncompressed(srv_page_size())) as page_no_t + 2;
    let step = (page - FSP_FIRST_INODE_PAGE_NO) % cycle;
    step == 0 || step == cycle.div_ceil(2)
}

fn dd_table_mut(t: &mut dyn Any) -> HaResult<&mut DdTable> {
    t.downcast_mut().ok_or(HaError::INTERNAL_ERROR)
}

impl Handlerton for InnobaseHton {
    /// `innobase_show_status`
    fn show_status(&self, thd: &mut Thd, stat: HaStatType) -> Vec<(String, String)> {
        if stat != HaStatType::EngineStatus || srv_read_only_mode() || self.srv.lock().is_none() {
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

    fn is_valid_tablespace_name(&self, thd: &mut Thd, command: Option<TsCommandType>, name: &str) -> bool {
        validate_tablespace_name(thd, command, name)
    }

    fn has_alter_tablespace(&self) -> bool {
        true
    }

    fn alter_tablespace(
        &self,
        thd: &mut Thd,
        info: &StAlterTablespace,
        old: Option<&dyn Any>,
        new: Option<&mut dyn Any>,
    ) -> HaResult<()> {
        let (old, new) = (old.and_then(|o| o.downcast_ref()), new.and_then(|n| n.downcast_mut()));
        tablespace::alter_tablespace(thd, info, old, new)
    }

    fn get_tablespace_statistics(
        &self,
        thd: &mut Thd,
        name: &str,
        file_name: &str,
        se_private_data: &dyn Any,
    ) -> Result<Option<HaTablespaceStatistics>, Reported> {
        innobase_get_tablespace_statistics(thd, name, file_name, se_private_data.downcast_ref()).map(Some)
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
        if high_level_read_only() && !is_dd_table(thd, info) {
            return Err(match thd.sql_command {
                Sqlcom::Truncate => HaError::TABLE_READONLY,
                _ => HaError::INNODB_READ_ONLY,
            });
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
        if srv_read_only_mode() || srv_force_recovery() >= SRV_FORCE_NO_UNDO_LOG_SCAN {
            return Err(HaError::TABLE_READONLY);
        }
        let t = dd_table.downcast_ref::<DdTable>().ok_or(HaError::INTERNAL_ERROR)?;
        if !t.partitions.is_empty() {
            return Self::for_each_partition(t, |suffix, t| self.delete_table(thd, &(name.to_owned() + suffix), t));
        }
        if let Some(id) = implicit_tablespace(t) {
            DictionaryClient::drop(thd, Kind::Tablespace, id);
        }
        for aux in fts_tables(thd, t)? {
            self.delete_table(thd, name, &*aux)?;
            DictionaryClient::drop(thd, Kind::AbstractTable, aux.id);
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
        if high_level_read_only() {
            warn_read_only_mode(thd);
            return Err(HaError::TABLE_READONLY);
        }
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
        if srv_force_recovery() > 0 {
            ib_log(
                INFORMATION_LEVEL,
                ER_IB_MSG_995,
                MODIFICATIONS_NOT_ALLOWED_MSG_FORCE_RECOVERY,
            );
            return Err(convert_error(dberr_t::DB_READ_ONLY));
        }
        let table = open_dict_table(t).map_err(convert_error)?;
        let path = format!("{to}.ibd");
        let name = fil_path_to_space_name(&path);
        if table.is_file_per_table() {
            ddl::make_way(thd, &path).map_err(convert_error)?;
            ddl::write_rename_log(thd, &table, &path).map_err(convert_error)?;
        }
        let _ = dict_stats_update_before_ddl(&table);
        dict_rename_table(&table, &name, &path).map_err(convert_error)?;
        let name = space_name(&path);
        if !table.is_temporary() {
            let _ = dict_stats_rename_table(&table.name, Some(&name));
        }
        // `fts_rename_aux_tables`: they are in the database of their table.
        if let Some(to_def) = dd_to.downcast_ref::<DdTable>().filter(|to| to.schema_id != t.schema_id) {
            let (schema_id, schema_ref) = (to_def.schema_id, to_def.schema_ref.clone());
            let beside =
                |path: &str, name: &str| format!("{}/{name}", path.rsplit_once('/').map_or(".", |(dir, _)| dir));
            for aux in fts_tables(thd, t)? {
                let mut new = DdTable::clone(&aux);
                (new.schema_id, new.schema_ref) = (schema_id, schema_ref.clone());
                self.rename_table(thd, &beside(from, &aux.name), &beside(to, &aux.name), &*aux, &mut new)?;
                DictionaryClient::update(thd, Arc::new(new));
            }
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
        let xid = server_xid(GLOBAL.server_id.get(), thd.query_id);
        let trx = thd_to_trx(thd);
        trx.ignore_durability = true;
        trx.prepare(&xid).map_err(convert_error)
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
        if !commits {
            match prepared[at].1.table_not_undoable() {
                Ok(None) => {}
                Ok(Some(_)) => return Some(Err(HaError::UNSUPPORTED)),
                Err(e) => return Some(Err(convert_error(e))),
            }
        }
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

    fn prepare_inplace_alter_table(&self, thd: &mut Thd, info: &AlterInplaceInfo, new: &dyn Any) -> HaResult<()> {
        let new = new.downcast_ref().ok_or(HaError::INTERNAL_ERROR)?;
        handler0alter::prepare_inplace_alter_table(thd, info, new)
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

    fn alter_autoextend_size(&self, thd: &mut Thd, table: &dyn Any, size: u64) -> HaResult<()> {
        let table = table.downcast_ref().ok_or(HaError::INTERNAL_ERROR)?;
        alter_autoextend_size(thd, table, size).map_err(|_| HaError::GENERIC)
    }

    fn is_dict_readonly(&self) -> bool {
        srv_read_only_mode() || srv_force_recovery() > 0
    }

    fn is_high_level_read_only(&self) -> bool {
        innodb::srv0srv::high_level_read_only()
    }

    fn recover_dictionary(&self) -> HaResult<()> {
        let is_logged =
            |xid: &Xid| server_xid_number(xid).map(|n| COMMITTED_XIDS.get().is_some_and(|all| all.contains(&n)));
        let mut srv = self.srv.lock();
        srv.as_mut()
            .map_or(Ok(()), |srv| srv.rollback_dictionary(&is_logged))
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

    /// `innobase_flush_logs`
    fn flush_logs(&self, binlog_group_flush: bool) -> HaResult<()> {
        let log = innodb::log0log::log_sys();
        match srv_flush_log_at_trx_commit.load(Relaxed) {
            0 if binlog_group_flush => (),
            2 if binlog_group_flush => log.write_up_to(log.get_lsn(), false),
            _ => log.flush_to_disk(),
        }
        Ok(())
    }
}

/// `DICT_MAX_FIELD_LEN_BY_FORMAT`: whether an index has more of a column than the row format of the table can hold
pub(crate) fn check_index_col_length(t: &DdTable, table_flags: u32) -> DbResult<()> {
    let most = match table_flags >> DICT_TF_POS_ATOMIC_BLOBS & 1 {
        0 => 767,
        _ => 3072,
    };
    let mut parts = t.indexes.iter().filter(|i| !i.hidden).flat_map(|i| &i.elements);
    match parts.any(|e| !e.hidden && e.length > most) {
        true => Err(dberr_t::DB_TOO_BIG_INDEX_COL),
        false => Ok(()),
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

/// The auxiliary tables of its FULLTEXT indexes, which only the engine sees (`fts_get_table_name`)
fn fts_tables(thd: &mut Thd, t: &DdTable) -> HaResult<Vec<Arc<DdTable>>> {
    if !t.indexes.iter().any(|i| i.type_ == EnumIndexType::Fulltext) && !t.columns.iter().any(|c| c.name == FTS_DOC_ID)
    {
        return Ok(Vec::new());
    }
    let prefix = format!("fts_{:016x}_", t.se_private_id);
    DictionaryClient::fetch_tables_hidden_by_se(thd, t.schema_id, &prefix).map_err(|_| HaError::GENERIC)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_server_names_transactions_as_mysql_does() {
        // From an undo page that MySQL 9.7.4 left behind
        let data = b"MySQLXid\x01\0\0\0\0\0\0\0\x10\x07\0\0\0\0\0\0";
        let mut xid = server_xid(1, 0x710);
        assert_eq!((&xid.data[..], xid.gtrid_length), (&data[..], 24));
        xid.data.resize(128, 0);
        assert_eq!(server_xid_number(&xid), Some(0x710));
        xid.gtrid_length = 20;
        assert_eq!(server_xid_number(&xid), None);
    }
}
