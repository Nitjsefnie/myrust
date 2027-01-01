// Copyright (c) 2004, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/tztime.cc (my_tz_full_init, tz_load_from_open_tables).

//! Time zones by name: what the tables `mysql.time_zone…` tell of one is read when somebody names it first, and kept.

use crate::auth::{get_field, get_number, put_field, put_number};
use crate::locked_tables::{LockedTables, close_locked_tables, open_and_lock_tables};
use crate::mdl::MdlContext;
use crate::table::TableName;
use crate::transaction::{trans_commit_implicit, trans_commit_stmt};
use error_log::{ERROR_LEVEL, Logged, log_err};
use errors::*;
use handler::{HaResult, KeyRange, RkeyFunction, Table, ha_close_connection, key_copy};
use mysys::tztime::{LsInfo, TZ_MAX_LEAPS, TZ_MAX_TIMES, TZ_MAX_TYPES, TimeZoneInfo, TranTypeInfo};
use parking_lot::Mutex;
use session::system_variables::global_system_variables_mut;
use session::{Thd, ThdShared, ThreadType};
use std::sync::Arc;

/// `tz_lsis`: shared by all zones with leap seconds, as they were when the first zone was read.
static TZ_LSIS: Mutex<Option<Vec<LsInfo>>> = Mutex::new(None);

/// `my_tz_full_init`
pub fn init() -> Result<(), Logged> {
    mysys::tztime::set_loader(load);
    let Some(name) = session::mysqld_options::OPT.default_time_zone.get() else {
        return Ok(());
    };
    match mysys::tztime::my_tz_find(&name) {
        Some(tz) => {
            global_system_variables_mut().time_zone = Some((&tz.get_name()[..]).into());
            Ok(())
        }
        None => {
            let name = String::from_utf8_lossy(&name);
            log_err!(ERROR_LEVEL, ER_TZ_UNKNOWN_OR_ILLEGAL_DEFAULT_TIME_ZONE, &name[..]);
            Err(Logged)
        }
    }
}

/// `open_trans_system_tables_for_read`: the transaction of the statement that names the zone is not touched.
fn load(name: &[u8]) -> Option<TimeZoneInfo> {
    let mut thd = Thd::from_shared(Arc::new(ThdShared::new_system(error_log::thread_id())));
    let thd = &mut thd;
    thd.system_thread = ThreadType::Background;
    // shortcut: this session has locked a table for writing itself if it takes longer; MySQL reads on under that lock.
    thd.variables.lock_wait_timeout = 5;
    thd.set_time();
    let names = [
        "time_zone_name",
        "time_zone",
        "time_zone_transition_type",
        "time_zone_transition",
        "time_zone_leap_second",
    ];
    let names = names.map(|table_name| TableName {
        db: "mysql".into(),
        table_name: table_name.into(),
    });
    let info = open_and_lock_tables(thd, &names, false).ok().and_then(|mut tables| {
        let info = load_from_open_tables(thd, &mut tables, name);
        close_locked_tables(thd, tables);
        info
    });
    let _ = trans_commit_stmt(thd).and_then(|()| trans_commit_implicit(thd));
    MdlContext::release_transactional_locks(thd);
    ha_close_connection(thd);
    info
}

/// `Ok(())` at the end of the rows. They are those whose first column has the value that stands in `record[0]`, or all.
fn rows(
    thd: &mut Thd,
    table: &mut Table,
    all: bool,
    mut row: impl FnMut(&mut Thd, &Table) -> Option<()>,
) -> Option<HaResult<()>> {
    let share = table.share.clone();
    let index = &share.keys[0];
    let length = u32::from(index.key_part[0].store_length);
    let mut key = vec![0; length as usize];
    key_copy(&mut key, &table.record[0], &share.fields, index, length);
    let range = KeyRange {
        key: &key,
        keypart_map: 1,
        flag: RkeyFunction::ReadKeyExact,
    };
    let mut read = table.ha_index_init(thd, 0, true).and_then(|()| match all {
        true => table.ha_index_first(thd),
        false => table.ha_index_read(thd, range),
    });
    let mut wanted = Some(());
    while read.is_ok() && wanted.is_some() {
        wanted = row(thd, table);
        read = match all {
            true => table.ha_index_next(thd),
            false => table.ha_index_next_same(thd, &key),
        };
    }
    let _ = table.ha_index_or_rnd_end();
    wanted?;
    Some(match read {
        Err(HaError::END_OF_FILE | HaError::KEY_NOT_FOUND) => Ok(()),
        other => other,
    })
}

fn leap_seconds(thd: &mut Thd, table: &mut Table) -> Option<Vec<LsInfo>> {
    let mut known = TZ_LSIS.lock();
    if let Some(known) = &*known {
        return Some(known.clone());
    }
    let mut lsis = Vec::new();
    let read = rows(thd, table, true, |thd, table| {
        if lsis.len() == TZ_MAX_LEAPS {
            log_err!(ERROR_LEVEL, ER_TZ_TOO_MANY_LEAPS_IN_LEAP_SECOND_TABLE);
            return None;
        }
        let trans = get_number(thd, table, 0).ok()?? as i64;
        let corr = get_number(thd, table, 1).ok()?? as i64;
        lsis.push(LsInfo { trans, corr });
        Some(())
    });
    if read?.is_err() {
        log_err!(ERROR_LEVEL, ER_TZ_ERROR_LOADING_LEAP_SECOND_TABLE);
        return None;
    }
    *known = Some(lsis.clone());
    Some(lsis)
}

/// `tz_load_from_open_tables`
fn load_from_open_tables(thd: &mut Thd, tables: &mut LockedTables, name: &[u8]) -> Option<TimeZoneInfo> {
    let [names, zones, types, transitions, leaps] = &mut tables[..] else {
        unreachable!("all five are open")
    };
    put_field(thd, names, 0, name);
    let mut id = None;
    let _ = rows(thd, names, false, |thd, table| {
        id = get_number(thd, table, 1).ok()?;
        Some(())
    });
    let id = id?;
    put_number(thd, zones, 0, Some(id));
    let mut uses_leap_seconds = None;
    let _ = rows(thd, zones, false, |thd, table| {
        uses_leap_seconds = Some(get_field(thd, table, 1).ok()? == b"Y");
        Some(())
    });
    let Some(uses_leap_seconds) = uses_leap_seconds else {
        log_err!(ERROR_LEVEL, ER_TZ_CANT_FIND_DESCRIPTION_FOR_TIME_ZONE_ID, id);
        return None;
    };
    let lsis = match uses_leap_seconds {
        true => leap_seconds(thd, leaps)?,
        false => Vec::new(),
    };

    put_number(thd, types, 0, Some(id));
    let mut ttis = Vec::new();
    let read = rows(thd, types, false, |thd, table| {
        let number = get_number(thd, table, 1).ok()?? as usize;
        if number >= TZ_MAX_TYPES {
            log_err!(ERROR_LEVEL, ER_TZ_TRANSITION_TYPE_TABLE_TYPE_TOO_LARGE);
            return None;
        }
        let none = TranTypeInfo {
            gmtoff: 0,
            is_dst: false,
        };
        ttis.resize(number + 1, none);
        ttis[number] = TranTypeInfo {
            gmtoff: get_number(thd, table, 2).ok()?? as i64,
            is_dst: get_number(thd, table, 3).ok()?? != 0,
        };
        Some(())
    });
    if read?.is_err() {
        log_err!(ERROR_LEVEL, ER_TZ_TRANSITION_TYPE_TABLE_LOAD_ERROR);
        return None;
    }

    put_number(thd, transitions, 0, Some(id));
    let mut ats = Vec::new();
    let read = rows(thd, transitions, false, |thd, table| {
        let time = get_number(thd, table, 1).ok()?? as i64;
        let number = get_number(thd, table, 2).ok()?? as usize;
        if ats.len() == TZ_MAX_TIMES {
            log_err!(ERROR_LEVEL, ER_TZ_TRANSITION_TABLE_TOO_MANY_TRANSITIONS);
            return None;
        }
        if number >= ttis.len() {
            log_err!(ERROR_LEVEL, ER_TZ_TRANSITION_TABLE_BAD_TRANSITION_TYPE);
            return None;
        }
        ats.push((time, number as u8));
        Some(())
    });
    if read?.is_err() {
        log_err!(ERROR_LEVEL, ER_TZ_TRANSITION_TABLE_LOAD_ERROR);
        return None;
    }
    if ttis.is_empty() {
        log_err!(ERROR_LEVEL, ER_TZ_NO_TRANSITION_TYPES_IN_TIME_ZONE);
        return None;
    }
    let info = TimeZoneInfo::new(&ats, ttis, lsis);
    if info.is_none() {
        log_err!(ERROR_LEVEL, ER_TZ_CANT_BUILD_MKTIME_MAP);
    }
    info
}
