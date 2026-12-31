// Copyright (c) 1996, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/read/read0read.cc, storage/innobase/include/read0types.h.
//! Read views: which transactions had committed when a consistent read began.

use crate::univ::*;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReadView {
    /// Changes by transactions with this number or a greater one are not seen,
    pub low_limit_id: trx_id_t,
    /// those by smaller ones than this are.
    pub up_limit_id: trx_id_t,
    pub creator_trx_id: trx_id_t,
    /// Transactions that were active when the view was made, in order
    pub ids: Vec<trx_id_t>,
    /// Undo logs of transactions that committed with a smaller number are not needed for the view.
    pub low_limit_no: trx_id_t,
}

impl ReadView {
    /// `prepare`: `ids` are the active transactions, `next` is the next number to be given out, `min_no` the smallest number
    /// of a transaction that is about to commit.
    pub fn new(creator: trx_id_t, ids: &[trx_id_t], next: trx_id_t, min_no: Option<trx_id_t>) -> Self {
        let ids: Vec<_> = ids.iter().copied().filter(|&i| i != creator).collect();
        ReadView {
            low_limit_id: next,
            up_limit_id: ids.first().copied().unwrap_or(next),
            creator_trx_id: creator,
            ids,
            low_limit_no: min_no.map_or(next, |n| n.min(next)),
        }
    }

    #[inline]
    pub fn changes_visible(&self, id: trx_id_t) -> bool {
        if id < self.up_limit_id || id == self.creator_trx_id {
            return true;
        }
        id < self.low_limit_id && self.ids.binary_search(&id).is_err()
    }

    /// Whether all changes up to that number are seen: for pages of secondary indexes
    #[inline]
    pub fn sees(&self, id: trx_id_t) -> bool {
        id < self.up_limit_id
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visibility() {
        let v = ReadView::new(7, &[3, 5, 7, 9], 11, Some(8));
        let seen = [
            (2, true),
            (3, false),
            (4, true),
            (5, false),
            (7, true),
            (9, false),
            (10, true),
            (11, false),
        ];
        for (id, want) in seen {
            assert_eq!(v.changes_visible(id), want, "{id}");
        }
        assert_eq!((v.up_limit_id, v.low_limit_no), (3, 8));
        let empty = ReadView::new(0, &[], 11, None);
        assert!(empty.changes_visible(10) && !empty.changes_visible(11) && empty.sees(10));
    }
}
