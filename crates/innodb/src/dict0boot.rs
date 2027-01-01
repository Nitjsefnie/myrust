// Copyright (c) 1996, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/dict/dict0boot.cc, storage/innobase/include/dict0boot.h,
// storage/innobase/include/dict0boot.ic.
//! The dictionary header, a page of the system tablespace: the next numbers for rows, tables, indexes and tablespaces.

use crate::db0err::*;
use crate::fil0types::*;
use crate::fsp0fsp::*;
use crate::fsp0types::*;
use crate::mtr0mtr::*;
use crate::page0page::*;
use crate::sync0rw::*;
use crate::sync0sync::*;
use crate::sync0types::*;
use crate::trx0sys::dict_hdr::*;
use crate::univ::*;

/// `dict0dd.h`: numbers of tables up to here are for those of the dictionary.
pub const DICT_MAX_DD_TABLES: table_id_t = 1024;

/// Numbers of the change buffer's tree: this and the tablespace
pub const DICT_IBUF_ID_MIN: index_id_t = 0xFFFF_FFFF_0000_0000;

/// `dict_sys->row_id`; `None` until the header was read
static ROW_ID: ib_mutex_t<Option<u64>> = ib_mutex_t::new(SYNC_DICT, None);

fn dict_hdr_get(mtr: &mut mtr_t) -> DbResult<ptr_t> {
    let b = mtr.page_get(page_id_t::new(TRX_SYS_SPACE, FSP_DICT_HDR_PAGE_NO), RW_X_LATCH)?;
    Ok(ptr_t::new(b, DICT_HDR))
}

/// `dict_boot`: numbers of rows go on behind all that may have been given out.
pub fn dict_boot() -> DbResult<()> {
    let mut mtr = mtr_t::start();
    let hdr = dict_hdr_get(&mut mtr)?;
    let margin = DICT_HDR_ROW_ID_WRITE_MARGIN;
    let stored = mtr.read_8(hdr.at(DICT_HDR_ROW_ID));
    *ROW_ID.enter() = Some(stored.next_multiple_of(margin) + margin);
    Ok(())
}

/// `dict_sys_get_new_row_id`: for a table without a primary key
pub fn dict_sys_get_new_row_id() -> DbResult<u64> {
    let mut next = ROW_ID.enter();
    let id = next.ok_or(dberr_t::DB_ERROR)?;
    if id.is_multiple_of(DICT_HDR_ROW_ID_WRITE_MARGIN) {
        // `dict_hdr_flush_row_id`
        let mut mtr = mtr_t::start();
        let hdr = dict_hdr_get(&mut mtr)?;
        mtr.write_8(hdr.at(DICT_HDR_ROW_ID), id);
    }
    *next = Some(id + 1);
    Ok(id)
}

/// `dict_sys->row_id`: the next number is greater than this one.
pub fn dict_sys_row_id_used(id: u64) {
    let mut next = ROW_ID.enter();
    *next = next.map(|n| n.max(id + 1));
}

fn get_new_id(field: usize) -> DbResult<u64> {
    let mut mtr = mtr_t::start();
    let hdr = dict_hdr_get(&mut mtr)?;
    let id = mtr.read_8(hdr.at(field)) + 1;
    mtr.write_8(hdr.at(field), id);
    Ok(id)
}

/// `dict_hdr_get_new_id`
pub fn dict_hdr_get_new_table_id() -> DbResult<table_id_t> {
    get_new_id(DICT_HDR_TABLE_ID)
}

pub fn dict_hdr_get_new_index_id() -> DbResult<index_id_t> {
    get_new_id(DICT_HDR_INDEX_ID)
}

/// `fil_assign_new_space_id`: `min` is the greatest number known to be in use.
pub fn dict_hdr_get_new_space_id(min: space_id_t) -> DbResult<space_id_t> {
    let mut mtr = mtr_t::start();
    let hdr = dict_hdr_get(&mut mtr)?;
    let id = mtr.read_4(hdr.at(DICT_HDR_MAX_SPACE_ID)).max(min) + 1;
    mtr.write_4(hdr.at(DICT_HDR_MAX_SPACE_ID), id);
    Ok(id)
}

/// `dict_hdr_create`
pub fn dict_hdr_create(mtr: &mut mtr_t) -> DbResult<()> {
    let b = fseg_create_general(mtr, TRX_SYS_SPACE, None, DICT_HDR + DICT_HDR_FSEG_HEADER, false)?;
    if mtr.id(b).page_no != FSP_DICT_HDR_PAGE_NO {
        return Err(dberr_t::DB_ERROR);
    }
    mtr.write_2(ptr_t::new(b, FIL_PAGE_TYPE), FIL_PAGE_TYPE_SYS as usize);
    let hdr = ptr_t::new(b, DICT_HDR);
    mtr.write_8(hdr.at(DICT_HDR_ROW_ID), 0);
    // The tables of the dictionary have numbers of their own.
    mtr.write_8(hdr.at(DICT_HDR_TABLE_ID), DICT_MAX_DD_TABLES);
    mtr.write_8(hdr.at(DICT_HDR_INDEX_ID), 0);
    mtr.write_4(hdr.at(DICT_HDR_MAX_SPACE_ID), 0);
    mtr.write_4(hdr.at(DICT_HDR_MIX_ID_LOW), 0);
    const { assert!(FSEG_HEADER_SIZE == 10) };
    Ok(())
}
