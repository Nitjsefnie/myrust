// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
//! What the tests share.

use item::*;
use session::{Reported, Thd};

/// The expressions of the tests have no names.
pub struct NoNames;

impl NameResolver for NoNames {
    fn resolve_field(
        &mut self,
        _: &mut Thd,
        _: &mut Items,
        _: &mut OpenTables,
        _: &mut ItemId,
    ) -> Result<(), Reported> {
        unreachable!()
    }
    fn resolve_ref(&mut self, _: &mut Thd, _: &mut Items, _: &mut OpenTables, _: &mut ItemId) -> Result<(), Reported> {
        unreachable!()
    }
    fn resolve_subquery(
        &mut self,
        _: &mut Thd,
        _: &mut Items,
        _: &mut OpenTables,
        _: &mut ItemId,
    ) -> Result<(), Reported> {
        unreachable!()
    }
    fn init_sum_func_check(&mut self, _: &mut Thd, _: &mut Items, _: ItemId) -> Result<(), Reported> {
        Ok(())
    }
    fn check_sum_func(&mut self, _: &mut Thd, _: &mut Items, _: &mut ItemId) -> Result<(), Reported> {
        Ok(())
    }
}
