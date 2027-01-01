// Copyright (c) 2011, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, libs/mysql/binlog/event/statement_events.h, statement_events.cpp, load_data_events.cpp, sql/log_event.cc (the write functions).

//! The events of statements, and what a statement needs to give the same again.

use crate::binlog_event::*;

/// `MAX_DBS_IN_EVENT_MTS`
pub const MAX_DBS_IN_EVENT_MTS: usize = 254;
/// `OVER_MAX_DBS_IN_EVENT_MTS`
const OVER_MAX_DBS_IN_EVENT_MTS: u8 = 254 + 1;
const MAX_SIZE_LOG_EVENT_STATUS: usize = 0xFFFF;

// `Query_event_status_vars`
const Q_FLAGS2_CODE: u8 = 0;
const Q_SQL_MODE_CODE: u8 = 1;
const Q_CATALOG_CODE: u8 = 2;
const Q_AUTO_INCREMENT: u8 = 3;
const Q_CHARSET_CODE: u8 = 4;
const Q_TIME_ZONE_CODE: u8 = 5;
const Q_CATALOG_NZ_CODE: u8 = 6;
const Q_LC_TIME_NAMES_CODE: u8 = 7;
const Q_CHARSET_DATABASE_CODE: u8 = 8;
const Q_TABLE_MAP_FOR_UPDATE_CODE: u8 = 9;
const Q_INVOKER: u8 = 11;
const Q_UPDATED_DB_NAMES: u8 = 12;
const Q_MICROSECONDS: u8 = 13;
const Q_EXPLICIT_DEFAULTS_FOR_TIMESTAMP: u8 = 16;
const Q_DDL_LOGGED_WITH_XID: u8 = 17;
const Q_DEFAULT_COLLATION_FOR_UTF8MB4: u8 = 18;
const Q_SQL_REQUIRE_PRIMARY_KEY: u8 = 19;
const Q_DEFAULT_TABLE_ENCRYPTION: u8 = 20;
const Q_ENABLE_CASCADE_TRIGGERS: u8 = 21;

/// What of the session a statement depends on: the status variables of a `Query_event`. What is `None` or empty is not written.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StatusVars {
    pub flags2: Option<u32>,
    pub sql_mode: Option<u64>,
    pub catalog: Vec<u8>,
    /// Increment and offset; 1 and 1 are not written.
    pub auto_increment: Option<[u16; 2]>,
    /// `character_set_client`, `collation_connection`, `collation_server`
    pub charset: Option<[u16; 3]>,
    pub time_zone: Vec<u8>,
    pub lc_time_names: u16,
    pub charset_database: u16,
    pub table_map_for_update: u64,
    /// User and host
    pub invoker: Option<[Vec<u8>; 2]>,
    /// `None`: too many, or not known
    pub updated_db_names: Option<Option<Vec<Vec<u8>>>>,
    pub microseconds: Option<u32>,
    pub explicit_defaults_ts: Option<bool>,
    pub ddl_xid: Option<u64>,
    pub default_collation_for_utf8mb4: u16,
    pub sql_require_primary_key: Option<bool>,
    pub default_table_encryption: Option<bool>,
    pub enable_cascade_triggers: Option<bool>,
}

/// One of `f`, if it is there
fn code(out: &mut Vec<u8>, code: u8, bytes: Option<&[u8]>) {
    if let Some(bytes) = bytes {
        out.push(code);
        out.extend_from_slice(bytes);
    }
}

fn with_len(out: &mut Vec<u8>, text: &[u8]) {
    out.push(text.len() as u8);
    out.extend_from_slice(text);
}

fn nonzero(n: u16) -> Option<[u8; 2]> {
    (n != 0).then(|| n.to_le_bytes())
}

impl StatusVars {
    fn write(&self, out: &mut Vec<u8>) {
        fn bytes<const N: usize>(b: &Option<[u8; N]>) -> Option<&[u8]> {
            b.as_ref().map(|b| &b[..])
        }
        let flag = |b: Option<bool>| b.map(|b| [u8::from(b)]);
        code(out, Q_FLAGS2_CODE, bytes(&self.flags2.map(u32::to_le_bytes)));
        code(out, Q_SQL_MODE_CODE, bytes(&self.sql_mode.map(u64::to_le_bytes)));
        if !self.catalog.is_empty() {
            out.push(Q_CATALOG_NZ_CODE);
            with_len(out, &self.catalog);
        }
        if let Some(numbers) = self.auto_increment.filter(|n| *n != [1, 1]) {
            out.push(Q_AUTO_INCREMENT);
            numbers.iter().for_each(|n| out.extend(n.to_le_bytes()));
        }
        if let Some(charset) = self.charset {
            out.push(Q_CHARSET_CODE);
            charset.iter().for_each(|n| out.extend(n.to_le_bytes()));
        }
        if !self.time_zone.is_empty() {
            out.push(Q_TIME_ZONE_CODE);
            with_len(out, &self.time_zone);
        }
        code(out, Q_LC_TIME_NAMES_CODE, bytes(&nonzero(self.lc_time_names)));
        code(out, Q_CHARSET_DATABASE_CODE, bytes(&nonzero(self.charset_database)));
        let map = (self.table_map_for_update != 0).then(|| self.table_map_for_update.to_le_bytes());
        code(out, Q_TABLE_MAP_FOR_UPDATE_CODE, bytes(&map));
        if let Some([user, host]) = &self.invoker {
            out.push(Q_INVOKER);
            with_len(out, user);
            with_len(out, host);
        }
        if let Some(names) = &self.updated_db_names {
            out.push(Q_UPDATED_DB_NAMES);
            match names {
                Some(names)
                    if names.len() <= MAX_DBS_IN_EVENT_MTS && !matches!(&names[..], [one] if one.is_empty()) =>
                {
                    out.push(names.len() as u8);
                    for name in names {
                        out.extend_from_slice(name);
                        out.push(0);
                    }
                }
                _ => out.push(OVER_MAX_DBS_IN_EVENT_MTS),
            }
        }
        if let Some(n) = self.microseconds {
            out.push(Q_MICROSECONDS);
            out.extend(&n.to_le_bytes()[..3]);
        }
        code(
            out,
            Q_EXPLICIT_DEFAULTS_FOR_TIMESTAMP,
            bytes(&flag(self.explicit_defaults_ts)),
        );
        code(out, Q_DDL_LOGGED_WITH_XID, bytes(&self.ddl_xid.map(u64::to_le_bytes)));
        code(
            out,
            Q_DEFAULT_COLLATION_FOR_UTF8MB4,
            bytes(&nonzero(self.default_collation_for_utf8mb4)),
        );
        code(
            out,
            Q_SQL_REQUIRE_PRIMARY_KEY,
            bytes(&flag(self.sql_require_primary_key)),
        );
        code(
            out,
            Q_DEFAULT_TABLE_ENCRYPTION,
            bytes(&flag(self.default_table_encryption)),
        );
        code(
            out,
            Q_ENABLE_CASCADE_TRIGGERS,
            bytes(&flag(self.enable_cascade_triggers)),
        );
    }

    fn read(r: &mut Reader) -> EventResult<Self> {
        let mut vars = StatusVars::default();
        while !r.is_empty() {
            match r.u8()? {
                Q_FLAGS2_CODE => vars.flags2 = Some(r.u32()?),
                Q_SQL_MODE_CODE => vars.sql_mode = Some(r.u64()?),
                c @ (Q_CATALOG_NZ_CODE | Q_CATALOG_CODE) => {
                    let len = r.u8()?;
                    vars.catalog = r.bytes(len.into())?.to_vec();
                    r.bytes(usize::from(c == Q_CATALOG_CODE && len > 0))?;
                }
                Q_AUTO_INCREMENT => vars.auto_increment = Some([r.u16()?, r.u16()?]),
                Q_CHARSET_CODE => vars.charset = Some([r.u16()?, r.u16()?, r.u16()?]),
                Q_TIME_ZONE_CODE => vars.time_zone = text(r)?,
                Q_LC_TIME_NAMES_CODE => vars.lc_time_names = r.u16()?,
                Q_CHARSET_DATABASE_CODE => vars.charset_database = r.u16()?,
                Q_TABLE_MAP_FOR_UPDATE_CODE => vars.table_map_for_update = r.u64()?,
                Q_MICROSECONDS => vars.microseconds = Some(r.uint(3)? as u32),
                Q_INVOKER => vars.invoker = Some([text(r)?, text(r)?]),
                Q_UPDATED_DB_NAMES => {
                    let n = r.u8()?;
                    if n == 0 {
                        return Err(EventError("Invalid MTA accessed databases"));
                    }
                    vars.updated_db_names = Some(match usize::from(n) <= MAX_DBS_IN_EVENT_MTS {
                        true => Some(
                            (0..n)
                                .map(|_| Ok(r.terminated()?.to_vec()))
                                .collect::<EventResult<_>>()?,
                        ),
                        false => None,
                    });
                }
                Q_EXPLICIT_DEFAULTS_FOR_TIMESTAMP => vars.explicit_defaults_ts = Some(r.u8()? != 0),
                Q_DDL_LOGGED_WITH_XID => vars.ddl_xid = Some(r.u64()?),
                Q_DEFAULT_COLLATION_FOR_UTF8MB4 => vars.default_collation_for_utf8mb4 = r.u16()?,
                Q_SQL_REQUIRE_PRIMARY_KEY => vars.sql_require_primary_key = Some(r.u8()? != 0),
                Q_DEFAULT_TABLE_ENCRYPTION => vars.default_table_encryption = Some(r.u8()? != 0),
                Q_ENABLE_CASCADE_TRIGGERS => vars.enable_cascade_triggers = Some(r.u8()? != 0),
                // A newer version's: nobody knows how long it is.
                _ => drop(r.rest()),
            }
        }
        Ok(vars)
    }
}

fn text(r: &mut Reader) -> EventResult<Vec<u8>> {
    let len = r.u8()?;
    Ok(r.bytes(len.into())?.to_vec())
}

/// `Execute_load_query_event`: where in the statement the name of the file stands that the events before have brought.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadQuery {
    pub file_id: u32,
    pub fn_pos_start: u32,
    pub fn_pos_end: u32,
    /// `LOAD_DUP_ERROR`, `LOAD_DUP_IGNORE`, `LOAD_DUP_REPLACE`
    pub dup_handling: u8,
}

/// `Query_event`, and with `load` an `Execute_load_query_event`
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QueryEvent {
    pub thread_id: u32,
    /// Seconds
    pub exec_time: u32,
    pub error_code: u16,
    pub status: StatusVars,
    pub db: Vec<u8>,
    pub query: Vec<u8>,
    pub load: Option<LoadQuery>,
}

impl QueryEvent {
    pub fn type_code(&self) -> LogEventType {
        match self.load {
            None => LogEventType::QUERY_EVENT,
            Some(_) => LogEventType::EXECUTE_LOAD_QUERY_EVENT,
        }
    }

    pub fn write_body(&self, out: &mut Vec<u8>) {
        out.extend(self.thread_id.to_le_bytes());
        out.extend(self.exec_time.to_le_bytes());
        out.push(self.db.len() as u8);
        out.extend(self.error_code.to_le_bytes());
        let at = out.len();
        out.extend([0; 2]);
        if let Some(load) = &self.load {
            out.extend(load.file_id.to_le_bytes());
            out.extend(load.fn_pos_start.to_le_bytes());
            out.extend(load.fn_pos_end.to_le_bytes());
            out.push(load.dup_handling);
        }
        let status = out.len();
        self.status.write(out);
        let len = (out.len() - status) as u16;
        out[at..at + 2].copy_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&self.db);
        out.push(0);
        out.extend_from_slice(&self.query);
    }

    pub fn read(r: &mut Reader, type_code: LogEventType) -> EventResult<Self> {
        let (thread_id, exec_time) = (r.u32()?, r.u32()?);
        let (db_len, error_code, status_len) = (r.u8()?, r.u16()?, r.u16()?);
        let mut load = None;
        if type_code == LogEventType::EXECUTE_LOAD_QUERY_EVENT {
            load = Some(LoadQuery {
                file_id: r.u32()?,
                fn_pos_start: r.u32()?,
                fn_pos_end: r.u32()?,
                dup_handling: r.u8()?,
            });
        }
        if usize::from(status_len) > r.0.len().min(MAX_SIZE_LOG_EVENT_STATUS) {
            return Err(EventError("Invalid status vars length in Query event"));
        }
        let status = StatusVars::read(&mut Reader(r.bytes(status_len.into())?))?;
        let db = r.bytes(db_len.into())?.to_vec();
        r.bytes(1)?;
        Ok(QueryEvent {
            thread_id,
            exec_time,
            error_code,
            status,
            db,
            query: r.rest().to_vec(),
            load,
        })
    }
}

/// `Intvar_event`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IntvarEvent {
    /// `LAST_INSERT_ID` is 1, `INSERT_ID` 2.
    pub type_: u8,
    pub val: u64,
}

pub const LAST_INSERT_ID_EVENT: u8 = 1;
pub const INSERT_ID_EVENT: u8 = 2;

impl IntvarEvent {
    pub fn write_body(&self, out: &mut Vec<u8>) {
        out.push(self.type_);
        out.extend(self.val.to_le_bytes());
    }

    pub fn var_type_name(&self) -> &'static str {
        match self.type_ {
            LAST_INSERT_ID_EVENT => "LAST_INSERT_ID",
            INSERT_ID_EVENT => "INSERT_ID",
            _ => "UNKNOWN",
        }
    }
}

/// `User_var_event`: a user variable that the statement reads
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UserVarEvent {
    pub name: Vec<u8>,
    pub value: Option<UserVarValue>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UserVarValue {
    /// `Item_result`: a text 0, a double 1, an integer 2, a decimal 4
    pub type_: u8,
    pub charset_number: u32,
    /// As in a user variable: eight bytes of a number; a decimal has its precision and scale before it.
    pub val: Vec<u8>,
    pub unsigned: bool,
}

impl UserVarEvent {
    pub fn write_body(&self, out: &mut Vec<u8>) {
        out.extend((self.name.len() as u32).to_le_bytes());
        out.extend_from_slice(&self.name);
        out.push(self.value.is_none().into());
        if let Some(value) = &self.value {
            out.push(value.type_);
            out.extend(value.charset_number.to_le_bytes());
            out.extend((value.val.len() as u32).to_le_bytes());
            out.extend_from_slice(&value.val);
            // INT_RESULT
            if value.type_ == 2 {
                out.push(value.unsigned.into());
            }
        }
    }

    pub fn read(r: &mut Reader) -> EventResult<Self> {
        let len = r.u32()? as usize;
        // NAME_LEN
        if len == 0 || len > 64 * 3 {
            return Err(EventError("Invalid name length"));
        }
        let name = r.bytes(len)?.to_vec();
        if r.u8()? != 0 {
            return Ok(UserVarEvent { name, value: None });
        }
        let type_ = r.u8()?;
        if !matches!(type_, 0 | 1 | 2 | 4) {
            return Err(EventError("Invalid type found while deserializing User_var_event"));
        }
        let (charset_number, len) = (r.u32()?, r.u32()? as usize);
        let value = UserVarValue {
            type_,
            charset_number,
            val: r.bytes(len)?.to_vec(),
            unsigned: !r.is_empty() && r.u8()? & 1 != 0,
        };
        Ok(UserVarEvent {
            name,
            value: Some(value),
        })
    }
}

/// `Append_block_event`, and the first one, `Begin_load_query_event`: a part of the file of a LOAD DATA
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppendBlockEvent {
    pub file_id: u32,
    pub block: Vec<u8>,
}

impl AppendBlockEvent {
    pub fn write_body(&self, out: &mut Vec<u8>) {
        out.extend(self.file_id.to_le_bytes());
        out.extend_from_slice(&self.block);
    }
}
