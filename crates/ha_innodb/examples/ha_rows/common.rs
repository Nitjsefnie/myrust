//! Tables of MySQL's, from the dictionary information in their files, opened through the traits of `handler`.
#![allow(dead_code)]

use dd::dd_table_share::{OpenAs, open_table_def};
use dd::sdi::{NoTablespaces, deserialize};
use dd::{EnumIndexType, Table as DdTable};
use ha_innodb::*;
use handler::*;
use session::Thd;
use std::sync::Arc;
use strings::SqlString;

/// The tables in a tablespace file, each as the dictionary has it
pub fn tables_of(space: u32) -> Vec<DdTable> {
    let sdi = innodb::dict0sdi::dict_sdi_read_all(&innodb::buf0buf::buf_pool(), space).unwrap();
    sdi.unwrap_or_default()
        .iter()
        .filter_map(|(_, _, json)| deserialize::<DdTable>("Table", json, &NoTablespaces).ok())
        .collect()
}

/// `None` where the table has something that the engine does not take yet.
pub fn share_of(thd: &mut Thd, t: &Arc<DdTable>, hton: &Arc<InnobaseHton>) -> Option<Arc<TableShare>> {
    let path = format!("./{}/{}", t.schema_ref, t.name);
    let how = OpenAs {
        db: &t.schema_ref,
        table_name: &t.name,
        path: &path,
        category: TableCategory::User,
        tmp_table: TmpTableType::NoTmpTable,
        table_map_id: 0,
    };
    let special = |i: &dd::Index| matches!(i.type_, EnumIndexType::Fulltext | EnumIndexType::Spatial);
    let computed = |i: &dd::Index| i.elements.iter().any(|e| t.columns[e.column_opx as usize].is_virtual);
    if t.indexes.iter().any(|i| special(i) || computed(i)) {
        return None;
    }
    Some(Arc::new(open_table_def(thd, t, &how, hton.clone()).unwrap()))
}

/// Opens the table and says that the statement uses all of its columns.
pub fn open(thd: &mut Thd, share: &Arc<TableShare>, lock: ExternalLock) -> Table {
    let mut t = Table::open(thd, share.clone(), 0).unwrap();
    let flags = if lock == ExternalLock::Write {
        ThrLockType::Write
    } else {
        ThrLockType::Read
    };
    t.file.store_lock(thd, flags);
    t.ha_external_lock(thd, lock).unwrap();
    for (n, f) in share.fields.iter().enumerate().filter(|(_, f)| f.stored_in_db()) {
        t.read_set.set(n as u32);
        if lock == ExternalLock::Write && f.stored_in_db() {
            t.write_set.set(n as u32);
        }
    }
    t.file.column_bitmaps_signal();
    t
}

/// The end of the statement, and of the transaction if it is one by itself
pub fn close(thd: &mut Thd, mut t: Table) {
    ha_commit_low(thd, false).unwrap();
    t.ha_external_lock(thd, ExternalLock::Unlock).unwrap();
    t.ha_reset().unwrap();
    t.file.close().unwrap();
}

/// The row as text, value by value: hexadecimal digits of what a client would get, or `\N`
pub fn row_text(thd: &mut Thd, t: &Table) -> String {
    let mut out = Vec::new();
    for f in t.share.fields.iter().filter(|f| f.stored_in_db()) {
        if f.is_null(&t.record[0]) {
            out.push("\\N".to_owned());
            continue;
        }
        let mut s = SqlString::default();
        let v = f.val_str(thd, &t.record[0], &mut s).unwrap();
        out.push(v.iter().map(|b| format!("{b:02X}")).collect());
    }
    out.join("\t")
}

/// How the example starts the engine
pub fn config(path: &std::path::Path) -> innodb::srv0start::srv_config_t {
    let mut cfg = innodb::srv0start::srv_config_t::new(path);
    cfg.buffer_pool_size = 32 << 20;
    cfg.redo_log_capacity = 16 << 20;
    cfg.rollback_segments = 4;
    cfg
}
