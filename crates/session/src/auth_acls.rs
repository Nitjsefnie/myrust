// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/auth/auth_acls.h, sql/auth/auth_acls.cc.

//! The privileges as bits of a number, and how the tables in `mysql` have them.

pub const SELECT_ACL: u64 = 1 << 0;
pub const INSERT_ACL: u64 = 1 << 1;
pub const UPDATE_ACL: u64 = 1 << 2;
pub const DELETE_ACL: u64 = 1 << 3;
pub const CREATE_ACL: u64 = 1 << 4;
pub const DROP_ACL: u64 = 1 << 5;
pub const RELOAD_ACL: u64 = 1 << 6;
pub const SHUTDOWN_ACL: u64 = 1 << 7;
pub const PROCESS_ACL: u64 = 1 << 8;
pub const FILE_ACL: u64 = 1 << 9;
pub const GRANT_ACL: u64 = 1 << 10;
pub const REFERENCES_ACL: u64 = 1 << 11;
pub const INDEX_ACL: u64 = 1 << 12;
pub const ALTER_ACL: u64 = 1 << 13;
pub const SHOW_DB_ACL: u64 = 1 << 14;
pub const SUPER_ACL: u64 = 1 << 15;
pub const CREATE_TMP_ACL: u64 = 1 << 16;
pub const LOCK_TABLES_ACL: u64 = 1 << 17;
pub const EXECUTE_ACL: u64 = 1 << 18;
pub const REPL_SLAVE_ACL: u64 = 1 << 19;
pub const REPL_CLIENT_ACL: u64 = 1 << 20;
pub const CREATE_VIEW_ACL: u64 = 1 << 21;
pub const SHOW_VIEW_ACL: u64 = 1 << 22;
pub const CREATE_PROC_ACL: u64 = 1 << 23;
pub const ALTER_PROC_ACL: u64 = 1 << 24;
pub const CREATE_USER_ACL: u64 = 1 << 25;
pub const EVENT_ACL: u64 = 1 << 26;
pub const TRIGGER_ACL: u64 = 1 << 27;
pub const CREATE_TABLESPACE_ACL: u64 = 1 << 28;
pub const CREATE_ROLE_ACL: u64 = 1 << 29;
pub const DROP_ROLE_ACL: u64 = 1 << 30;
/// `NO_ACCESS`: a bit that is no privilege, "not looked up yet".
pub const NO_ACCESS: u64 = 1 << 31;
pub const ALL_ACCESS: u64 = NO_ACCESS - 1;

pub const DB_OP_ACLS: u64 =
    TABLE_OP_ACLS | CREATE_TMP_ACL | LOCK_TABLES_ACL | EXECUTE_ACL | CREATE_PROC_ACL | ALTER_PROC_ACL | EVENT_ACL;
/// What one may have on a column of a view
pub const VIEW_ANY_ACL: u64 = SELECT_ACL | UPDATE_ACL | INSERT_ACL | DELETE_ACL;
pub const TABLE_OP_ACLS: u64 = SELECT_ACL
    | INSERT_ACL
    | UPDATE_ACL
    | DELETE_ACL
    | CREATE_ACL
    | DROP_ACL
    | REFERENCES_ACL
    | INDEX_ACL
    | ALTER_ACL
    | CREATE_VIEW_ACL
    | SHOW_VIEW_ACL
    | TRIGGER_ACL;
pub const PROC_OP_ACLS: u64 = ALTER_PROC_ACL | EXECUTE_ACL;
pub const DB_ACLS: u64 = DB_OP_ACLS | GRANT_ACL;
pub const TABLE_ACLS: u64 = TABLE_OP_ACLS | GRANT_ACL;
pub const COL_ACLS: u64 = SELECT_ACL | INSERT_ACL | UPDATE_ACL | REFERENCES_ACL;
pub const PROC_ACLS: u64 = PROC_OP_ACLS | GRANT_ACL;
pub const SHOW_PROC_ACLS: u64 = PROC_OP_ACLS | CREATE_PROC_ACL;
/// Every privilege there is.
pub const GLOBAL_ACLS: u64 = ALL_ACCESS;
pub const DEFAULT_CREATE_PROC_ACLS: u64 = PROC_OP_ACLS;
/// What anybody may do with a temporary table of their own.
pub const TMP_TABLE_ACLS: u64 =
    SELECT_ACL | INSERT_ACL | UPDATE_ACL | DELETE_ACL | CREATE_ACL | DROP_ACL | INDEX_ACL | ALTER_ACL;

const DB_CHUNK0: u64 = SELECT_ACL | INSERT_ACL | UPDATE_ACL | DELETE_ACL | CREATE_ACL | DROP_ACL;
const DB_CHUNK1: u64 = GRANT_ACL | REFERENCES_ACL | INDEX_ACL | ALTER_ACL;
const DB_CHUNK2: u64 = CREATE_TMP_ACL | LOCK_TABLES_ACL;
const DB_CHUNK3: u64 = CREATE_VIEW_ACL | SHOW_VIEW_ACL | CREATE_PROC_ACL | ALTER_PROC_ACL;
const DB_CHUNK5: u64 = EVENT_ACL | TRIGGER_ACL;
const TBL_CHUNK2: u64 = CREATE_VIEW_ACL | SHOW_VIEW_ACL;

/// From the order of the columns of `mysql.db`.
pub fn fix_rights_for_db(a: u64) -> u64 {
    a & DB_CHUNK0
        | a << 4 & DB_CHUNK1
        | a << 6 & DB_CHUNK2
        | a << 9 & DB_CHUNK3
        | a << 2 & EXECUTE_ACL
        | a << 9 & DB_CHUNK5
}

pub fn get_rights_for_db(a: u64) -> u64 {
    a & DB_CHUNK0
        | (a & DB_CHUNK1) >> 4
        | (a & DB_CHUNK2) >> 6
        | (a & DB_CHUNK3) >> 9
        | (a & EXECUTE_ACL) >> 2
        | (a & DB_CHUNK5) >> 9
}

/// From the SET `mysql.tables_priv.Table_priv`.
pub fn fix_rights_for_table(a: u64) -> u64 {
    a & DB_CHUNK0 | a << 4 & DB_CHUNK1 | a << 11 & TBL_CHUNK2 | a << 15 & TRIGGER_ACL
}

pub fn get_rights_for_table(a: u64) -> u64 {
    a & DB_CHUNK0 | (a & DB_CHUNK1) >> 4 | (a & TBL_CHUNK2) >> 11 | (a & TRIGGER_ACL) >> 15
}

pub fn fix_rights_for_column(a: u64) -> u64 {
    a & 7 | (a & !7) << 8
}

pub fn get_rights_for_column(a: u64) -> u64 {
    a & 7 | a >> 8
}

pub fn fix_rights_for_procedure(a: u64) -> u64 {
    a << 18 & EXECUTE_ACL | a << 23 & ALTER_PROC_ACL | a << 8 & GRANT_ACL
}

pub fn get_rights_for_procedure(a: u64) -> u64 {
    (a & EXECUTE_ACL) >> 18 | (a & ALTER_PROC_ACL) >> 23 | (a & GRANT_ACL) >> 8
}

/// `global_acls_vector`: the names, by the number of the bit.
pub const GLOBAL_ACLS_VECTOR: [&str; 31] = [
    "SELECT",
    "INSERT",
    "UPDATE",
    "DELETE",
    "CREATE",
    "DROP",
    "RELOAD",
    "SHUTDOWN",
    "PROCESS",
    "FILE",
    "GRANT",
    "REFERENCES",
    "INDEX",
    "ALTER",
    "SHOW DATABASES",
    "SUPER",
    "CREATE TEMPORARY TABLES",
    "LOCK TABLES",
    "EXECUTE",
    "REPLICATION SLAVE",
    "REPLICATION CLIENT",
    "CREATE VIEW",
    "SHOW VIEW",
    "CREATE ROUTINE",
    "ALTER ROUTINE",
    "CREATE USER",
    "EVENT",
    "TRIGGER",
    "CREATE TABLESPACE",
    "CREATE ROLE",
    "DROP ROLE",
];

/// The names of the bits that are set, in their order.
pub fn acl_names(access: u64) -> impl Iterator<Item = &'static str> {
    let all = GLOBAL_ACLS_VECTOR.iter().enumerate();
    all.filter(move |(i, _)| access >> i & 1 != 0).map(|(_, name)| *name)
}

/// `get_privilege_desc`: as errors name them, as many as fit in 128 bytes.
pub fn get_privilege_desc(access: u64) -> String {
    let mut out = String::new();
    for name in acl_names(access) {
        if out.len() + name.len() < 127 {
            out += name;
            out += ", ";
        }
    }
    out.truncate(out.len().saturating_sub(2));
    out
}
