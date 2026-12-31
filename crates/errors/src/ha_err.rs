// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, include/my_base.h.

/// What a storage engine answers instead of a row: `HA_ERR_…`, or an `errno` of the system below 120.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[must_use]
pub struct HaError(pub i32);

impl HaError {
    pub const KEY_NOT_FOUND: HaError = HaError(120);
    pub const FOUND_DUPP_KEY: HaError = HaError(121);
    pub const INTERNAL_ERROR: HaError = HaError(122);
    pub const RECORD_CHANGED: HaError = HaError(123);
    pub const WRONG_INDEX: HaError = HaError(124);
    pub const ROLLED_BACK: HaError = HaError(125);
    pub const CRASHED: HaError = HaError(126);
    pub const WRONG_IN_RECORD: HaError = HaError(127);
    pub const OUT_OF_MEM: HaError = HaError(128);
    pub const NOT_A_TABLE: HaError = HaError(130);
    pub const WRONG_COMMAND: HaError = HaError(131);
    pub const OLD_FILE: HaError = HaError(132);
    pub const NO_ACTIVE_RECORD: HaError = HaError(133);
    pub const RECORD_DELETED: HaError = HaError(134);
    pub const RECORD_FILE_FULL: HaError = HaError(135);
    pub const INDEX_FILE_FULL: HaError = HaError(136);
    pub const END_OF_FILE: HaError = HaError(137);
    pub const UNSUPPORTED: HaError = HaError(138);
    pub const TOO_BIG_ROW: HaError = HaError(139);
    pub const FOUND_DUPP_UNIQUE: HaError = HaError(141);
    pub const UNKNOWN_CHARSET: HaError = HaError(142);
    pub const WRONG_MRG_TABLE_DEF: HaError = HaError(143);
    pub const CRASHED_ON_REPAIR: HaError = HaError(144);
    pub const CRASHED_ON_USAGE: HaError = HaError(145);
    pub const LOCK_WAIT_TIMEOUT: HaError = HaError(146);
    pub const LOCK_TABLE_FULL: HaError = HaError(147);
    pub const READ_ONLY_TRANSACTION: HaError = HaError(148);
    pub const LOCK_DEADLOCK: HaError = HaError(149);
    pub const CANNOT_ADD_FOREIGN: HaError = HaError(150);
    pub const NO_REFERENCED_ROW: HaError = HaError(151);
    pub const ROW_IS_REFERENCED: HaError = HaError(152);
    pub const NO_SAVEPOINT: HaError = HaError(153);
    pub const NON_UNIQUE_BLOCK_SIZE: HaError = HaError(154);
    pub const NO_SUCH_TABLE: HaError = HaError(155);
    pub const TABLE_EXIST: HaError = HaError(156);
    pub const NO_CONNECTION: HaError = HaError(157);
    pub const NULL_IN_SPATIAL: HaError = HaError(158);
    pub const TABLE_DEF_CHANGED: HaError = HaError(159);
    pub const NO_PARTITION_FOUND: HaError = HaError(160);
    pub const RBR_LOGGING_FAILED: HaError = HaError(161);
    pub const DROP_INDEX_FK: HaError = HaError(162);
    pub const FOREIGN_DUPLICATE_KEY: HaError = HaError(163);
    pub const TABLE_NEEDS_UPGRADE: HaError = HaError(164);
    pub const TABLE_READONLY: HaError = HaError(165);
    pub const AUTOINC_READ_FAILED: HaError = HaError(166);
    pub const AUTOINC_ERANGE: HaError = HaError(167);
    pub const GENERIC: HaError = HaError(168);
    pub const RECORD_IS_THE_SAME: HaError = HaError(169);
    pub const LOGGING_IMPOSSIBLE: HaError = HaError(170);
    pub const CORRUPT_EVENT: HaError = HaError(171);
    pub const NEW_FILE: HaError = HaError(172);
    pub const ROWS_EVENT_APPLY: HaError = HaError(173);
    pub const INITIALIZATION: HaError = HaError(174);
    pub const FILE_TOO_SHORT: HaError = HaError(175);
    pub const WRONG_CRC: HaError = HaError(176);
    pub const TOO_MANY_CONCURRENT_TRXS: HaError = HaError(177);
    pub const NOT_IN_LOCK_PARTITIONS: HaError = HaError(178);
    pub const INDEX_COL_TOO_LONG: HaError = HaError(179);
    pub const INDEX_CORRUPT: HaError = HaError(180);
    pub const UNDO_REC_TOO_BIG: HaError = HaError(181);
    pub const TABLE_IN_FK_CHECK: HaError = HaError(183);
    pub const TABLESPACE_EXISTS: HaError = HaError(184);
    pub const TOO_MANY_FIELDS: HaError = HaError(185);
    pub const ROW_IN_WRONG_PARTITION: HaError = HaError(186);
    pub const INNODB_READ_ONLY: HaError = HaError(187);
    pub const FTS_EXCEED_RESULT_CACHE_LIMIT: HaError = HaError(188);
    pub const TEMP_FILE_WRITE_FAILURE: HaError = HaError(189);
    pub const INNODB_FORCED_RECOVERY: HaError = HaError(190);
    pub const FTS_TOO_MANY_WORDS_IN_PHRASE: HaError = HaError(191);
    pub const FK_DEPTH_EXCEEDED: HaError = HaError(192);
    pub const SE_OUT_OF_MEMORY: HaError = HaError(194);
    pub const TABLE_CORRUPT: HaError = HaError(195);
    pub const QUERY_INTERRUPTED: HaError = HaError(196);
    pub const TABLESPACE_MISSING: HaError = HaError(197);
    pub const TABLESPACE_IS_NOT_EMPTY: HaError = HaError(198);
    pub const WRONG_FILE_NAME: HaError = HaError(199);
    pub const NOT_ALLOWED_COMMAND: HaError = HaError(200);
    pub const COMPUTE_FAILED: HaError = HaError(201);
    pub const ROW_FORMAT_CHANGED: HaError = HaError(202);
    pub const NO_WAIT_LOCK: HaError = HaError(203);
    pub const DISK_FULL_NOWAIT: HaError = HaError(204);
    pub const NO_SESSION_TEMP: HaError = HaError(205);
    pub const WRONG_TABLE_NAME: HaError = HaError(206);
    pub const TOO_LONG_PATH: HaError = HaError(207);
    pub const SAMPLING_INIT_FAILED: HaError = HaError(208);
    pub const FTS_TOO_MANY_NESTED_EXP: HaError = HaError(209);
}

impl From<std::io::Error> for HaError {
    fn from(e: std::io::Error) -> HaError {
        HaError(e.raw_os_error().unwrap_or(HaError::INTERNAL_ERROR.0))
    }
}
