// Copyright (c) 1995, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/include/fut0lst.h, storage/innobase/include/fut0lst.ic,
// storage/innobase/fut/fut0lst.cc.
//! File-based two-way lists: a base node with the length and the first and last node, nodes with their neighbours.

use crate::db0err::*;
use crate::fil0types::*;
use crate::mach0data::*;
use crate::mtr0mtr::*;
use crate::sync0rw::*;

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

/// `flst_write_addr`
pub fn flst_write_addr(mtr: &mut mtr_t, p: ptr_t, addr: fil_addr_t) {
    mtr.write_4(p.at(FIL_ADDR_PAGE), addr.page);
    mtr.write_2(p.at(FIL_ADDR_BYTE), addr.boffset);
}

fn read_addr(mtr: &mtr_t, p: ptr_t) -> fil_addr_t {
    flst_read_addr(mtr.page(p.b), p.o)
}

/// Fields that are of the size and in the state of a new list: `flst_init`
pub fn flst_init(mtr: &mut mtr_t, base: ptr_t) {
    mtr.write_4(base.at(FLST_LEN), 0);
    flst_write_addr(mtr, base.at(FLST_FIRST), FIL_ADDR_NULL);
    flst_write_addr(mtr, base.at(FLST_LAST), FIL_ADDR_NULL);
}

fn add_to_len(mtr: &mut mtr_t, base: ptr_t, n: i32) {
    let len = mtr.read_4(base.at(FLST_LEN));
    mtr.write_4(base.at(FLST_LEN), len.wrapping_add_signed(n));
}

fn flst_add_to_empty(mtr: &mut mtr_t, base: ptr_t, node: ptr_t) {
    let addr = mtr.fsp_addr(node);
    flst_write_addr(mtr, base.at(FLST_FIRST), addr);
    flst_write_addr(mtr, base.at(FLST_LAST), addr);
    flst_write_addr(mtr, node.at(FLST_PREV), FIL_ADDR_NULL);
    flst_write_addr(mtr, node.at(FLST_NEXT), FIL_ADDR_NULL);
    add_to_len(mtr, base, 1);
}

pub fn flst_add_last(mtr: &mut mtr_t, base: ptr_t, node: ptr_t) -> DbResult<()> {
    if mtr.read_4(base.at(FLST_LEN)) == 0 {
        flst_add_to_empty(mtr, base, node);
        return Ok(());
    }
    let last = read_addr(mtr, base.at(FLST_LAST));
    let last = mtr.fut_get_ptr(mtr.id(base.b).space, last, RW_X_LATCH)?;
    flst_insert_after(mtr, base, last, node)
}

pub fn flst_add_first(mtr: &mut mtr_t, base: ptr_t, node: ptr_t) -> DbResult<()> {
    if mtr.read_4(base.at(FLST_LEN)) == 0 {
        flst_add_to_empty(mtr, base, node);
        return Ok(());
    }
    let first = read_addr(mtr, base.at(FLST_FIRST));
    let first = mtr.fut_get_ptr(mtr.id(base.b).space, first, RW_X_LATCH)?;
    flst_insert_before(mtr, base, node, first)
}

/// Inserts `node2` after `node1`.
pub fn flst_insert_after(mtr: &mut mtr_t, base: ptr_t, node1: ptr_t, node2: ptr_t) -> DbResult<()> {
    let (addr1, addr2) = (mtr.fsp_addr(node1), mtr.fsp_addr(node2));
    let addr3 = read_addr(mtr, node1.at(FLST_NEXT));
    let node3 = neighbour(mtr, node1, addr3)?;
    flst_write_addr(mtr, node2.at(FLST_PREV), addr1);
    flst_write_addr(mtr, node2.at(FLST_NEXT), addr3);
    let back = node3.map_or(base.at(FLST_LAST), |n| n.at(FLST_PREV));
    flst_write_addr(mtr, back, addr2);
    flst_write_addr(mtr, node1.at(FLST_NEXT), addr2);
    add_to_len(mtr, base, 1);
    Ok(())
}

/// Inserts `node2` before `node3`.
pub fn flst_insert_before(mtr: &mut mtr_t, base: ptr_t, node2: ptr_t, node3: ptr_t) -> DbResult<()> {
    let (addr2, addr3) = (mtr.fsp_addr(node2), mtr.fsp_addr(node3));
    let addr1 = read_addr(mtr, node3.at(FLST_PREV));
    let node1 = neighbour(mtr, node3, addr1)?;
    flst_write_addr(mtr, node2.at(FLST_PREV), addr1);
    flst_write_addr(mtr, node2.at(FLST_NEXT), addr3);
    let forth = node1.map_or(base.at(FLST_FIRST), |n| n.at(FLST_NEXT));
    flst_write_addr(mtr, forth, addr2);
    flst_write_addr(mtr, node3.at(FLST_PREV), addr2);
    add_to_len(mtr, base, 1);
    Ok(())
}

fn neighbour(mtr: &mut mtr_t, node: ptr_t, addr: fil_addr_t) -> DbResult<Option<ptr_t>> {
    if addr.is_null() {
        return Ok(None);
    }
    mtr.fut_get_ptr(mtr.id(node.b).space, addr, RW_X_LATCH).map(Some)
}

pub fn flst_remove(mtr: &mut mtr_t, base: ptr_t, node2: ptr_t) -> DbResult<()> {
    let addr1 = read_addr(mtr, node2.at(FLST_PREV));
    let addr3 = read_addr(mtr, node2.at(FLST_NEXT));
    let (node1, node3) = (neighbour(mtr, node2, addr1)?, neighbour(mtr, node2, addr3)?);
    let forth = node1.map_or(base.at(FLST_FIRST), |n| n.at(FLST_NEXT));
    flst_write_addr(mtr, forth, addr3);
    let back = node3.map_or(base.at(FLST_LAST), |n| n.at(FLST_PREV));
    flst_write_addr(mtr, back, addr1);
    add_to_len(mtr, base, -1);
    Ok(())
}
