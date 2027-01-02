// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, include/ft_global.h, sql/handler.h (Ft_hints).

//! What MATCH asks an engine for.

pub const FT_NL: u32 = 0;
pub const FT_BOOL: u32 = 1;
pub const FT_SORTED: u32 = 2;
pub const FT_EXPAND: u32 = 4;
pub const FT_NO_RANKING: u32 = 8;
pub const HA_FT_MAXCHARLEN: u32 = 84;
pub const FTS_DOC_ID_COL_NAME: &str = "FTS_DOC_ID";
/// Any FULLTEXT index
pub const NO_SUCH_KEY: u32 = u32::MAX;

/// `ft_operation`
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub enum FtOperation {
    #[default]
    Undefined,
    No,
    Gt,
    Ge,
}

#[derive(Clone, Copy, Debug)]
pub struct FtHints {
    pub flags: u32,
    pub op_type: FtOperation,
    pub op_value: f64,
    pub limit: u64,
}

impl FtHints {
    pub fn new(flags: u32) -> Self {
        FtHints {
            flags,
            op_type: FtOperation::Undefined,
            op_value: 0.0,
            limit: crate::HA_POS_ERROR,
        }
    }
}

/// `FT_INFO`, `_ft_vft`
pub trait FtInfo: Send {
    /// The rank of the row read last; `doc_id`: `Handler::ft_doc_id`
    fn find_relevance(&mut self, doc_id: u64) -> f32;
    /// That of the row that `Handler::ft_read` has given last
    fn get_relevance(&self) -> f32;
    fn get_docid(&self) -> u64;
    fn count_matches(&self) -> u64;
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any;
}
