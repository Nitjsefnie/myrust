// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/handler.cc (handler::clone).

//! More openings of a table for one statement: it reads an index through one while it reads the rows through another.

use crate::*;
use session::{Reported, Thd};

impl Table {
    /// `handler::clone`: opens the table once more; gives the place among `clones`, where the other one stays until the statement ends.
    pub fn ha_clone(&mut self, thd: &mut Thd) -> Result<usize, Reported> {
        let mut clone = Box::new(Table::new(self.share.clone()));
        clone.part_info = self.part_info.as_ref().map(|p| Box::new(p.for_clone()));
        if let Err(error) = clone.open_engine(thd, 0) {
            return Err(self.print_error(thd, error));
        }
        clone.created = true;
        clone.file.set_select_lock(self.file.select_lock());
        self.clones.push(Some(clone));
        Ok(self.clones.len() - 1)
    }

    /// Opens an index of a clone that reads nothing but the columns of the index and the position of the row.
    pub fn open_clone_index(&mut self, thd: &mut Thd, clone: usize, key: u32, sorted: bool) -> HaResult<()> {
        let lock_type = self.state.lock_type;
        let clone = self.clones[clone].as_mut().expect("nobody uses it");
        if clone.state.lock_type == ExternalLock::Unlock {
            clone.ha_external_lock(thd, lock_type)?;
        }
        clone.set_keyread(true);
        clone.mark_columns_used_by_index(key, 0);
        clone.prepare_for_position();
        clone.ha_index_init(thd, key, sorted)
    }

    /// `dsmrr_close`: ends the scan of a clone, which stays open.
    pub fn end_clone_scan(&mut self, thd: &mut Thd, clone: usize) {
        if let Some(clone) = self.clones[clone].as_mut().filter(|c| c.state.inited != Inited::None) {
            let _ = clone.ha_index_or_rnd_end();
            let _ = clone.ha_external_lock(thd, ExternalLock::Unlock);
        }
    }

    /// `DsMrr_impl::reset`: the statement is over.
    pub fn close_clones(&mut self, thd: &mut Thd) {
        for mut clone in std::mem::take(&mut self.clones).into_iter().flatten() {
            let _ = clone.ha_index_or_rnd_end();
            if clone.state.lock_type != ExternalLock::Unlock {
                let _ = clone.ha_external_lock(thd, ExternalLock::Unlock);
            }
            let _ = clone.close();
        }
    }
}
