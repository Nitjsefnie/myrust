// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/handler/ha_innodb.cc (innobase_hton and its functions).

//! The engine as a whole: start and end, tables made and dropped, statements and transactions of sessions.

use crate::dict0dd::*;
use crate::ha_innodb::*;
use dd::{DictionaryClient, EnumIndexType, EnumRowFormat, Table as DdTable, Tablespace, TablespaceFile};
use errors::HaError;
use handler::*;
use innodb::db0err::*;
use innodb::dict0boot::*;
use innodb::dict0crea::*;
use innodb::dict0dict::*;
use innodb::dict0mem::*;
use innodb::fil0fil::*;
use innodb::fsp0types::*;
use innodb::lock0lock::lock_unlock_table_autoinc;
use innodb::srv0start::*;
use innodb::trx0trx::*;
use innodb::trx0undo::Xid;
use innodb::univ::*;
use parking_lot::Mutex;
use session::query_options::{OPTION_BEGIN, OPTION_NOT_AUTOCOMMIT};
use session::{Slot, Thd};
use std::any::Any;
use std::sync::Arc;

pub(crate) const ENGINE_NAME: &str = "InnoDB";
/// `DB_TYPE_INNODB`
const DB_TYPE_INNODB: u8 = 12;

/// What a session has in InnoDB: `innodb_session_t`, `thd_to_trx`
#[derive(Default)]
pub struct innodb_session_t {
    pub trx: trx_t,
    pub n_mysql_tables_in_use: usize,
}

impl Slot for innodb_session_t {}

/// `thd_get_trx_isolation`
pub(crate) fn tx_isolation(thd: &Thd) -> isolation_level_t {
    match thd.one_shot_tx.0.unwrap_or(thd.variables.transaction_isolation) {
        0 => READ_UNCOMMITTED,
        1 => READ_COMMITTED,
        2 => REPEATABLE_READ,
        _ => SERIALIZABLE,
    }
}

/// `thd_test_options(thd, OPTION_NOT_AUTOCOMMIT | OPTION_BEGIN)`
pub(crate) fn in_transaction(thd: &Thd) -> bool {
    thd.variables.option_bits & (OPTION_NOT_AUTOCOMMIT | OPTION_BEGIN) != 0
}

/// `innobase_register_trx`
pub(crate) fn register_trx(thd: &mut Thd, hton: &Arc<dyn Handlerton>) {
    trans_register_ha(thd, false, hton);
    if in_transaction(thd) {
        trans_register_ha(thd, true, hton);
    }
}

/// The end of a statement for one table: `ha_innobase::external_lock(F_UNLCK)`
pub(crate) fn statement_unlocks(thd: &mut Thd) -> DbResult<()> {
    let autocommit = !in_transaction(thd);
    let s = thd.slot::<innodb_session_t>();
    s.n_mysql_tables_in_use = s.n_mysql_tables_in_use.saturating_sub(1);
    if s.n_mysql_tables_in_use > 0 {
        return Ok(());
    }
    if autocommit {
        // A read alone is over: nobody will come to commit it.
        if s.trx.is_started() && !s.trx.is_rseg_updated() {
            return s.trx.commit();
        }
    } else if s.trx.isolation_level <= READ_COMMITTED {
        s.trx.close_read_view();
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
    /// `innobase_init`, `innobase_dict_recover`: starts on a data directory and rolls back what a crash interrupted. `find`
    /// gives the dictionary's table with a `se_private_id`.
    pub fn start(
        cfg: &srv_config_t,
        find: impl Fn(table_id_t) -> Option<Arc<DdTable>> + Send + Sync + 'static,
    ) -> DbResult<Arc<InnobaseHton>> {
        let mut srv = srv_start(cfg)?;
        dict_sys().set_loader(Some(Box::new(move |id| {
            find(id).map(|t| open_dict_table(&t)).transpose()
        })));
        for mut trx in srv.rollback_recovered(cfg)? {
            // shortcut: no binary log and no XA yet that could know better: what was only prepared is rolled back.
            trx.rollback()?;
        }
        Ok(Arc::new(InnobaseHton {
            srv: Mutex::new(Some(srv)),
        }))
    }

    /// `innodb_shutdown`
    pub fn shutdown(&self) -> DbResult<()> {
        self.srv.lock().take().map_or(Ok(()), srv_t::shutdown)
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
        let table_id = dict_hdr_get_new_table_id().map_err(convert_error)?;
        let mut space = SRV_TMP_SPACE_ID;
        if !temporary {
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
                if !temporary {
                    let _ = fil_delete_tablespace(space);
                }
                return Err(convert_error(e));
            }
        };
        *table.state.autoinc.enter() = info.auto_increment_value;
        if info.auto_increment_value > 1 {
            t.se_private_data.set("autoinc", info.auto_increment_value - 1);
        }
        if !temporary {
            Self::create_implicit_tablespace(thd, name, space, table_flags, t).map_err(|_| HaError::GENERIC)?;
        }
        dict_sys().add(Arc::new(table));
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
        let mut ts = Tablespace {
            name: fil_path_to_space_name(&path),
            engine: ENGINE_NAME.into(),
            files: vec![TablespaceFile {
                ordinal_position: 1,
                filename: path,
                ..Default::default()
            }],
            ..Default::default()
        };
        let p = &mut ts.se_private_data;
        p.set("flags", dict_tf_to_fsp_flags(table_flags));
        p.set("id", space);
        p.set("server_version", dd::sdi::MYSQL_VERSION_ID);
        p.set("space_version", 1);
        p.set("state", "normal");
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
        let whole_transaction = all || !in_transaction(thd);
        let trx = &mut thd.slot::<innodb_session_t>().trx;
        lock_unlock_table_autoinc(trx);
        if whole_transaction { whole(trx) } else { statement(trx) }.map_err(convert_error)
    }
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
        HTON_SUPPORTS_EXTENDED_KEYS | HTON_SUPPORTS_FOREIGN_KEYS | HTON_SUPPORTS_GENERATED_INVISIBLE_PK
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

    fn delete_table(&self, _thd: &mut Thd, _name: &str, dd_table: &dyn Any) -> HaResult<()> {
        let t = dd_table.downcast_ref::<DdTable>().ok_or(HaError::INTERNAL_ERROR)?;
        match open_dict_table(t) {
            Ok(table) => dict_drop_table(&table).map_err(convert_error),
            // A file that is gone already needs no dropping.
            Err(dberr_t::DB_TABLESPACE_NOT_FOUND | dberr_t::DB_NOT_FOUND) => Ok(()),
            Err(e) => Err(convert_error(e)),
        }
    }

    fn rename_table(
        &self,
        _thd: &mut Thd,
        _from: &str,
        to: &str,
        dd_from: &dyn Any,
        _dd_to: &mut dyn Any,
    ) -> HaResult<()> {
        let t = dd_from.downcast_ref::<DdTable>().ok_or(HaError::INTERNAL_ERROR)?;
        let table = open_dict_table(t).map_err(convert_error)?;
        let path = format!("{to}.ibd");
        dict_rename_table(&table, &fil_path_to_space_name(&path), &path).map_err(convert_error)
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
        if !all && in_transaction(thd) {
            thd.slot::<innodb_session_t>().trx.mark_sql_stat_end();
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
        thd.slot::<innodb_session_t>().trx.prepare(&xid).map_err(convert_error)
    }

    fn savepoint_set(&self, thd: &mut Thd, name: &str) -> HaResult<()> {
        thd.slot::<innodb_session_t>()
            .trx
            .savepoint(name, 0)
            .map_err(convert_error)
    }

    fn savepoint_rollback(&self, thd: &mut Thd, name: &str) -> HaResult<()> {
        let r = thd.slot::<innodb_session_t>().trx.rollback_to_savepoint(name);
        r.map(|_| ()).map_err(convert_error)
    }

    fn savepoint_release(&self, thd: &mut Thd, name: &str) -> HaResult<()> {
        thd.slot::<innodb_session_t>()
            .trx
            .release_savepoint(name)
            .map_err(convert_error)
    }

    /// `innobase_start_trx_and_assign_read_view`
    fn start_consistent_snapshot(&self, thd: &mut Thd) -> HaResult<()> {
        let level = tx_isolation(thd);
        let trx = &mut thd.slot::<innodb_session_t>().trx;
        if !trx.is_started() {
            trx.isolation_level = level;
        }
        trx.start_if_not_started(false).map_err(convert_error)?;
        if level == REPEATABLE_READ {
            trx.assign_read_view();
        }
        Ok(())
    }

    /// `innobase_close_connection`
    fn close_connection(&self, thd: &mut Thd) {
        let trx = &mut thd.slot::<innodb_session_t>().trx;
        // The session is over: there is nobody to tell.
        let _ = trx.rollback();
    }

    fn flush_logs(&self) -> HaResult<()> {
        innodb::log0log::log_sys().flush_to_disk();
        Ok(())
    }
}
