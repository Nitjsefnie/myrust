// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/handler/ha_innodb.cc (innobase_hton and its functions).

//! The engine as a whole: start and end, tables made and dropped, statements and transactions of sessions.

use crate::dict0dd::*;
use crate::ha_innodb::*;
use dd::cache::Object;
use dd::{
    DictionaryClient, EnumIndexType, EnumRowFormat, Kind, Properties, Table as DdTable, Tablespace, TablespaceFile,
};
use errors::HaError;
use handler::*;
use innodb::db0err::*;
use innodb::dict0boot::*;
use innodb::dict0crea::*;
use innodb::dict0dict::*;
use innodb::dict0mem::*;
use innodb::dict0persist::dict_persist_load;
use innodb::dict0sdi::dict_sdi_set;
use innodb::fil0fil::*;
use innodb::fsp0fsp::fsp_seg_inodes_per_page;
use innodb::fsp0types::*;
use innodb::lock0lock::*;
use innodb::srv0start::*;
use innodb::trx0purge::purge_sys;
use innodb::trx0trx::*;
use innodb::trx0undo::Xid;
use innodb::univ::*;
use parking_lot::Mutex;
use session::{GLOBAL, KilledState, Severity, Slot, Thd, ThreadType};
use std::any::Any;
use std::sync::Arc;

pub(crate) const ENGINE_NAME: &str = "InnoDB";

/// `innodb_init_params`: what the options say, for the data directory that is the current one
pub fn innodb_init_params() -> srv_config_t {
    let mut cfg = srv_config_t::new(".");
    cfg.buffer_pool_size = GLOBAL.innodb_buffer_pool_size.get() as usize;
    cfg.redo_log_capacity = GLOBAL.innodb_redo_log_capacity.get();
    // OFF and `DETECT_ONLY` write no copies.
    cfg.doublewrite = matches!(GLOBAL.innodb_doublewrite.get(), 1 | 3 | 5);
    cfg.rollback_segments = GLOBAL.innodb_rollback_segments.get() as usize;
    cfg
}

/// What a session has in InnoDB: `innodb_session_t`
#[derive(Default)]
pub struct innodb_session_t {
    /// Away only while a row is read, which needs the session beside it.
    pub(crate) trx: Option<Box<trx_t>>,
    pub n_mysql_tables_in_use: usize,
}

impl Slot for innodb_session_t {}

/// `check_trx_exists`: the transaction of the session, which a kill wakes where it waits for a lock.
pub(crate) fn thd_to_trx(thd: &mut Thd) -> &mut trx_t {
    let shared = thd.shared.clone();
    thd.slot::<innodb_session_t>().trx.get_or_insert_with(|| {
        let mut trx = Box::new(trx_t::default());
        let me = trx.shared.clone();
        trx.wait_hook = Some(Box::new(move |begins| {
            if !begins {
                return shared.exit_cond();
            }
            let mine = me.clone();
            shared.enter_cond(move || lock_trx_kill(&mine));
            if shared.killed() != KilledState::NotKilled {
                lock_trx_kill(&me);
            }
        }));
        trx
    })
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
    if d.space != TRX_SYS_SPACE && !fsp_is_system_temporary(d.space) {
        let path = fil_system().get_scanned_filename_by_space_id(d.space);
        let path = path.unwrap_or_else(|| format!("./{}.ibd", d.name));
        fil_ibd_open(d.space, &fil_path_to_space_name(&path), &path)?;
    }
    dict_sys().add(d);
    dict_sys().get(t.se_private_id).ok_or(dberr_t::DB_TABLE_NOT_FOUND)
}

pub struct InnobaseHton {
    srv: Mutex<Option<srv_t>>,
}

impl std::fmt::Debug for InnobaseHton {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(ENGINE_NAME)
    }
}

impl InnobaseHton {
    /// `innobase_init`, `innobase_ddse_dict_init`: opens the files, or makes them, and applies the redo log.
    pub fn start(cfg: &srv_config_t) -> DbResult<Arc<InnobaseHton>> {
        let srv = srv_start(cfg)?;
        Ok(Arc::new(InnobaseHton {
            srv: Mutex::new(Some(srv)),
        }))
    }

    /// `innobase_dict_recover`: once the dictionary is there, rolls back what a crash interrupted, and begins to purge. `find`
    /// gives the dictionary's table with a `se_private_id`.
    pub fn dict_recover(
        &self,
        cfg: &srv_config_t,
        find: impl Fn(table_id_t) -> Option<Arc<DdTable>> + Send + Sync + 'static,
    ) -> DbResult<()> {
        dict_sys().set_loader(Some(Box::new(move |id| {
            find(id).map(|t| open_dict_table(&t)).transpose()
        })));
        let mut srv = self.srv.lock();
        let Some(srv) = &mut *srv else { return Ok(()) };
        dict_persist_load(&srv.recovery.metadata)?;
        for mut trx in srv.rollback_recovered(cfg)? {
            // shortcut: no binary log and no XA yet that could know better: what was only prepared is rolled back.
            trx.rollback()?;
        }
        Ok(())
    }

    /// `innodb_shutdown`
    pub fn shutdown(&self) -> DbResult<()> {
        let Some(srv) = self.srv.lock().take() else {
            return Ok(());
        };
        if GLOBAL.innodb_fast_shutdown.get() == 0 {
            purge_sys().purge_all()?;
        }
        srv.shutdown()
    }

    fn create(thd: &mut Thd, name: &str, share: &TableShare, info: &HaCreateInfo, t: &mut DdTable) -> HaResult<()> {
        let unsupported = info.row_type == RowType::Compressed
            || info.key_block_size != 0
            || !info.compress.is_empty()
            || !t.partitions.is_empty()
            || t.indexes.iter().any(|i| {
                matches!(i.type_, EnumIndexType::Fulltext | EnumIndexType::Spatial)
                    || i.elements.iter().any(|e| t.columns[e.column_opx as usize].is_virtual)
            });
        if unsupported {
            return Err(HaError::UNSUPPORTED);
        }
        if is_dd_table(thd, info) {
            return Self::create_dd_table(thd, t).map_err(convert_error);
        }
        get_extra_columns_and_keys(t);
        t.row_format = match info.row_type {
            RowType::Redundant => EnumRowFormat::Redundant,
            RowType::Compact => EnumRowFormat::Compact,
            _ => EnumRowFormat::Dynamic,
        };
        let comp = t.row_format != EnumRowFormat::Redundant;
        let table_flags = match t.row_format {
            EnumRowFormat::Redundant => 0,
            EnumRowFormat::Compact => DICT_TF_COMPACT,
            _ => DICT_TF_COMPACT | 1 << DICT_TF_POS_ATOMIC_BLOBS,
        };
        let temporary = share.tmp_table != TmpTableType::NoTmpTable;
        // The tablespace of the dictionary holds the server's other tables, too.
        let shared = info.tablespace.as_deref() == Some(DICT_SPACE_NAME);
        let table_id = dict_hdr_get_new_table_id().map_err(convert_error)?;
        let mut space = if shared { DICT_SPACE_ID } else { SRV_TMP_SPACE_ID };
        if shared {
            t.indexes.iter_mut().for_each(|i| i.tablespace_id = t.tablespace_id);
        } else if !temporary {
            let known = fil_space_ids().into_iter().chain(fil_system().scanned_ids());
            let used = known.filter(|&id| id < DICT_MIN_UNDO_SPACE_ID).max().unwrap_or(0);
            space = dict_hdr_get_new_space_id(used).map_err(convert_error)?;
            let path = format!("{name}.ibd");
            let space_name = fil_path_to_space_name(&path);
            dict_build_tablespace_for_table(space, &space_name, &path, table_flags).map_err(convert_error)?;
        }
        let made = Self::create_trees(t, table_id, space, comp).and_then(|()| dd_fill_dict_table(t));
        let table = match made {
            Ok(table) => table,
            Err(e) => {
                if !temporary && !shared {
                    let _ = fil_delete_tablespace(space);
                }
                return Err(convert_error(e));
            }
        };
        *table.state.autoinc.enter() = info.auto_increment_value;
        if t.columns.iter().any(|c| c.is_auto_increment) {
            dd_set_autoinc(&mut t.se_private_data, info.auto_increment_value);
        }
        if !temporary && !shared {
            Self::create_implicit_tablespace(thd, name, space, table_flags, t).map_err(|_| HaError::GENERIC)?;
        }
        dict_sys().add(Arc::new(table));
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
        for (n, ix) in t.indexes.iter_mut().enumerate() {
            let id = dict_hdr_get_new_index_id()?;
            let typ = if n == 0 { DICT_CLUSTERED | DICT_UNIQUE } else { 0 };
            let root = dict_create_index_tree(space, typ, id, comp)?;
            let p = &mut ix.se_private_data;
            p.set("id", id);
            p.set("space_id", space);
            p.set("table_id", table_id);
            p.set("root", root);
            p.set("trx_id", 0);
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
        t: &mut DdTable,
    ) -> Result<(), session::Reported> {
        let path = format!("{name}.ibd");
        let mut ts = tablespace(
            space,
            &fil_path_to_space_name(&path),
            &path,
            dict_tf_to_fsp_flags(table_flags),
            "normal",
        );
        ts.options.set("autoextend_size", 0);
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
        if whole_transaction { whole(trx) } else { statement(trx) }.map_err(convert_error)
    }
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
    let p = &mut ts.se_private_data;
    p.set("flags", flags);
    p.set("id", id);
    p.set("server_version", dd::sdi::MYSQL_VERSION_ID);
    p.set("space_version", 1);
    p.set("state", state);
    ts
}

/// The tablespaces that the engine makes itself: those that the dictionary needs first, and the others
pub fn predefined_tablespaces(cfg: &srv_config_t) -> (Vec<Tablespace>, Vec<Tablespace>) {
    let flags = predefined_flags();
    let first = vec![
        tablespace(DICT_SPACE_ID, DICT_SPACE_NAME, DICT_SPACE_FILE, flags, "normal"),
        tablespace(TRX_SYS_SPACE, "innodb_system", &cfg.data_files[0], flags, "normal"),
    ];
    let mut spaces: Vec<space_id_t> = fil_space_ids();
    spaces.retain(|&id| id != TRX_SYS_SPACE && fsp_is_undo_tablespace(id));
    spaces.sort_unstable_by(|a, b| b.cmp(a));
    let undo = spaces.into_iter().map(|id| {
        let num = innodb::trx0sys::undo_id2num(id);
        (
            id,
            format!("innodb_undo_{num:03}"),
            format!("./undo_{num:03}"),
            0,
            "active",
        )
    });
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

/// `dd_set_autoinc`: the number before the next one. The version tells an older one in `innodb_dynamic_metadata` from it.
fn dd_set_autoinc(p: &mut Properties, autoinc: u64) {
    let version = if p.exists("autoinc") {
        p.get("version").unwrap_or(0) + 1
    } else {
        0u64
    };
    p.set("autoinc", autoinc.saturating_sub(1));
    p.set("version", version);
}

/// The number of the tablespace that is the table's own, if it has one
fn implicit_tablespace(t: &DdTable) -> Option<dd::ObjectId> {
    let id = t.indexes.first()?.tablespace_id.0;
    (id != dd::INVALID_OBJECT_ID && t.tablespace_id.0 == dd::INVALID_OBJECT_ID).then_some(id)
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

    fn create_handler(&self, _partitioned: bool) -> Box<dyn Handler> {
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
        Self::create(thd, name, share, info, dd_table_mut(dd_table)?)
    }

    fn delete_table(&self, thd: &mut Thd, _name: &str, dd_table: &dyn Any) -> HaResult<()> {
        let t = dd_table.downcast_ref::<DdTable>().ok_or(HaError::INTERNAL_ERROR)?;
        if let Some(id) = implicit_tablespace(t) {
            DictionaryClient::drop(thd, Kind::Tablespace, id);
        }
        match open_dict_table(t) {
            Ok(table) => dict_drop_table(&table).map_err(convert_error),
            // A file that is gone already needs no dropping.
            Err(dberr_t::DB_TABLESPACE_NOT_FOUND | dberr_t::DB_NOT_FOUND) => Ok(()),
            Err(e) => Err(convert_error(e)),
        }
    }

    fn rename_table(
        &self,
        thd: &mut Thd,
        _from: &str,
        to: &str,
        dd_from: &dyn Any,
        _dd_to: &mut dyn Any,
    ) -> HaResult<()> {
        let t = dd_from.downcast_ref::<DdTable>().ok_or(HaError::INTERNAL_ERROR)?;
        let table = open_dict_table(t).map_err(convert_error)?;
        let path = format!("{to}.ibd");
        let name = fil_path_to_space_name(&path);
        dict_rename_table(&table, &name, &path).map_err(convert_error)?;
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

    fn flush_logs(&self) -> HaResult<()> {
        innodb::log0log::log_sys().flush_to_disk();
        Ok(())
    }
}
