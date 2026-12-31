// Copyright (c) 2010, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/parse_tree_nodes.h: the statements of sql/sql_admin.h.

//! `ANALYZE`, `CHECK`, `CHECKSUM`, `OPTIMIZE`, `REPAIR`, `CACHE INDEX`, `LOAD INDEX`.

use crate::lex_string::LexString;
use crate::parse_tree_nodes::{IndexHint, TableIdent};

// `HA_CHECK_OPT::flags`, by the names and values in `include/my_check_opt.h`.
pub const T_CHECK_ONLY_CHANGED: u32 = 1 << 5;
pub const T_EXTEND: u32 = 1 << 9;
pub const T_FAST: u32 = 1 << 10;
pub const T_MEDIUM: u32 = 1 << 14;
pub const T_QUICK: u32 = 1 << 15;
// `HA_CHECK_OPT::sql_flags`
pub const TT_USEFRM: u32 = 1;
pub const TT_FOR_UPGRADE: u32 = 2;

/// `mi_check_type`, `mi_repair_type`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MiFlags {
    /// Bits `T_*`.
    pub flags: u32,
    /// Bits `TT_*`.
    pub sql_flags: u32,
}

impl std::ops::BitOr for MiFlags {
    type Output = MiFlags;
    fn bitor(self, other: MiFlags) -> MiFlags {
        MiFlags {
            flags: self.flags | other.flags,
            sql_flags: self.sql_flags | other.sql_flags,
        }
    }
}

/// `opt_histogram`
#[derive(Clone, Debug, Default)]
pub enum Histogram {
    #[default]
    None,
    Update {
        columns: Vec<LexString>,
        param: HistogramParam,
    },
    Drop {
        columns: Vec<LexString>,
    },
}

#[derive(Clone, Debug)]
pub enum HistogramParam {
    Buckets {
        num_buckets: u32,
        auto_update: bool,
    },
    /// `USING DATA '...'`
    Data(LexString),
}

/// `PT_assign_to_keycache`, `PT_preload_keys`
#[derive(Clone, Debug)]
pub struct KeycacheTable {
    pub table: TableIdent,
    pub partition: AdmPartition,
    pub opt_cache_key_list: Option<Vec<IndexHint>>,
    /// Of `LOAD INDEX` only.
    pub ignore_leaves: bool,
}

/// `PT_adm_partition`
#[derive(Clone, Debug, Default)]
pub enum AdmPartition {
    /// No `PARTITION` was given.
    #[default]
    None,
    All,
    Names(Vec<LexString>),
}

impl AdmPartition {
    pub(crate) fn new(names: Option<Vec<LexString>>) -> AdmPartition {
        names.map_or(AdmPartition::All, AdmPartition::Names)
    }
}
