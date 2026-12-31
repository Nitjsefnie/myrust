// Copyright (c) 1995, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/include/fut0lst.h, storage/innobase/include/fut0lst.ic.
//! File-based two-way lists: a base node with the length and the first and last node, nodes with their neighbours.

use crate::fil0types::*;
use crate::mach0data::*;

pub const FLST_BASE_NODE_SIZE: usize = 4 + 2 * FIL_ADDR_SIZE;
pub const FLST_NODE_SIZE: usize = 2 * FIL_ADDR_SIZE;
pub const FLST_LEN: usize = 0;
pub const FLST_FIRST: usize = 4;
pub const FLST_LAST: usize = 4 + FIL_ADDR_SIZE;
pub const FLST_PREV: usize = 0;
pub const FLST_NEXT: usize = FIL_ADDR_SIZE;

pub fn flst_read_addr(page: &[u8], o: usize) -> fil_addr_t {
    fil_addr_t {
        page: mach_read_from_4(page, o + FIL_ADDR_PAGE),
        boffset: mach_read_from_2(page, o + FIL_ADDR_BYTE),
    }
}

/// Of a base node
pub fn flst_get_len(page: &[u8], base: usize) -> u32 {
    mach_read_from_4(page, base + FLST_LEN)
}

pub fn flst_get_first(page: &[u8], base: usize) -> fil_addr_t {
    flst_read_addr(page, base + FLST_FIRST)
}

pub fn flst_get_last(page: &[u8], base: usize) -> fil_addr_t {
    flst_read_addr(page, base + FLST_LAST)
}

pub fn flst_get_next_addr(page: &[u8], node: usize) -> fil_addr_t {
    flst_read_addr(page, node + FLST_NEXT)
}

pub fn flst_get_prev_addr(page: &[u8], node: usize) -> fil_addr_t {
    flst_read_addr(page, node + FLST_PREV)
}
