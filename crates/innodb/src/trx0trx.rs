// Copyright (c) 1996, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/trx/trx0trx.cc, storage/innobase/include/trx0trx.h.
//! Transactions.

use crate::univ::*;

/// A transaction, as its own thread sees it
#[derive(Debug, Default)]
pub struct trx_t {
    pub id: trx_id_t,
    /// Number of the next undo record
    pub undo_no: undo_no_t,
}

impl trx_t {
    /// The transaction and the number of its last undo record, as pages of external values remember who wrote them
    pub fn last_undo(&self) -> (trx_id_t, undo_no_t) {
        (self.id, self.undo_no.wrapping_sub(1))
    }
}
