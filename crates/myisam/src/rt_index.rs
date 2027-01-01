// Copyright (c) 2002, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/myisam/rt_index.cc.

//! R-trees. They wait for geometry: until then no table has such a key, since `mi_create` refuses it.

use crate::myisamdef::*;
use handler::*;

const TODO: &str = "storage/myisam/rt_index.cc";

impl MiInfo {
    pub fn rtree_insert(&mut self, _: &MyisamShare, _: usize, _: &mut [u8], _: usize) -> HaResult<()> {
        todo!("{TODO}: rtree_insert")
    }
    pub fn rtree_delete(&mut self, _: &MyisamShare, _: usize, _: &mut [u8], _: usize) -> HaResult<()> {
        todo!("{TODO}: rtree_delete")
    }
    pub fn rtree_find_first(&mut self, _: &MyisamShare, _: usize, _: &[u8], _: usize, _: u32) -> HaResult<()> {
        todo!("{TODO}: rtree_find_first")
    }
    pub fn rtree_find_next(&mut self, _: &MyisamShare, _: usize, _: u32) -> HaResult<bool> {
        todo!("{TODO}: rtree_find_next")
    }
    pub fn rtree_step(&mut self, _: &MyisamShare, _: usize, _first: bool, _back: bool) -> HaResult<bool> {
        todo!("{TODO}: rtree_get_first, rtree_get_next")
    }
    pub fn rtree_records_in_range(&mut self, _: &MyisamShare, _: usize, _: Option<KeyRange>) -> u64 {
        todo!("{TODO}: rtree_estimate")
    }
}
