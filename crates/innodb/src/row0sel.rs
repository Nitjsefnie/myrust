// Copyright (c) 1997, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/row/row0sel.cc.
//! Reading rows: a plain scan of an index, and values from InnoDB's form to that of MySQL's record buffer.

use std::sync::Arc;

use crate::data0type::*;
use crate::db0err::*;
use crate::dict0mem::*;
use crate::fil0fil::PageSource;
use crate::fil0types::*;
use crate::lob0lob::*;
use crate::mach0data::*;
use crate::page0page::*;
use crate::rem0rec::*;
use crate::row0mysql::*;
use crate::univ::*;

/// `btr_node_ptr_get_child_page_no`: the last field of a node pointer
pub fn btr_node_ptr_get_child_page_no(p: &[u8], rec: usize, offsets: &Offsets) -> page_no_t {
    let (o, len) = offsets.nth_low(offsets.n_fields() - 1);
    debug_assert_eq!(len as usize, REC_NODE_PTR_SIZE);
    mach_read_from_4(p, rec + o)
}

/// Calls `f` for every record of the leaf level that is not marked deleted, in key order, whatever transaction wrote it.
/// `f` returns whether to go on.
pub fn row_scan_index<S: PageSource>(
    src: &S,
    index: &Arc<dict_index_t>,
    mut f: impl FnMut(&[u8], usize, &Offsets) -> DbResult<bool>,
) -> DbResult<()> {
    let comp = index.table.is_comp();
    let mut offsets = Offsets::new();
    let mut page_no = index.page;
    let mut level = None;
    while page_no != FIL_NULL {
        page_no = src.with_page(page_id_t::new(index.space, page_no), |p| {
            let this = page_get_level(p);
            if !fil_page_index_page_check(p)
                || page_is_comp(p) != comp
                || page_get_index_id(p) != index.id && index.typ & DICT_SDI == 0
                || level.is_some_and(|l| l != this)
                || page_simple_validate(p).is_err()
            {
                return Err(dberr_t::DB_CORRUPTION);
            }
            let mut rec = page_rec_get_next(p, page_get_infimum_offset(p));
            if this > 0 {
                level = Some(this - 1);
                rec_get_offsets(p, rec, index, &mut offsets, ULINT_UNDEFINED);
                return Ok(btr_node_ptr_get_child_page_no(p, rec, &offsets));
            }
            level = Some(0);
            while !page_rec_is_supremum(rec) {
                if !rec_get_deleted_flag(p, rec, comp) {
                    rec_get_offsets(p, rec, index, &mut offsets, ULINT_UNDEFINED);
                    if !rec_validate(rec, &offsets, p.len()) {
                        return Err(dberr_t::DB_CORRUPTION);
                    }
                    if !f(p, rec, &offsets)? {
                        return Ok(FIL_NULL);
                    }
                }
                rec = page_rec_get_next(p, rec);
            }
            Ok(mach_read_from_4(p, FIL_PAGE_NEXT))
        })??;
    }
    Ok(())
}

/// Appends the value of field `n` to `out`, read from LOB pages if it is there. False for NULL.
pub fn row_sel_fetch_field<S: PageSource>(
    src: &S,
    index: &dict_index_t,
    p: &[u8],
    rec: usize,
    offsets: &Offsets,
    n: usize,
    out: &mut Vec<u8>,
) -> DbResult<bool> {
    let Some(v) = rec_get_nth_field(p, rec, offsets, index, n) else {
        return Ok(false);
    };
    if offsets.nth_extern(index, n) {
        btr_copy_externally_stored_field(src, v, out)?;
    } else {
        out.extend_from_slice(v);
    }
    Ok(true)
}

/// `row_sel_field_store_in_mysql_format`: writes a value that is not NULL to its place in MySQL's record buffer. For a
/// BLOB or geometry only the length is stored and `false` returned: what stands for the pointer is the server's.
pub fn row_sel_field_store_in_mysql_format(dest: &mut [u8], templ: &mysql_row_templ_t, data: &[u8]) -> bool {
    let len = data.len();
    match templ.typ {
        DATA_INT => {
            for (d, s) in dest[..len].iter_mut().zip(data.iter().rev()) {
                *d = *s;
            }
            if !templ.is_unsigned {
                dest[len - 1] ^= 128;
            }
        }
        DATA_VARCHAR | DATA_VARMYSQL | DATA_BINARY => {
            if templ.mysql_type == DATA_MYSQL_TRUE_VARCHAR {
                let n = templ.mysql_length_bytes;
                dest[..n].copy_from_slice(&(len as u32).to_le_bytes()[..n]);
                dest[n..n + len].copy_from_slice(data);
                return true;
            }
            dest[..len].copy_from_slice(data);
            row_mysql_pad_col(templ.mbminlen, &mut dest[len..templ.mysql_col_len]);
        }
        DATA_BLOB | DATA_POINT | DATA_VAR_POINT | DATA_GEOMETRY => {
            let n = templ.mysql_col_len - 8;
            dest[..templ.mysql_col_len].fill(0);
            dest[..n].copy_from_slice(&(len as u32).to_le_bytes()[..n]);
            return false;
        }
        DATA_MYSQL => {
            dest[..len].copy_from_slice(data);
            if templ.mbminlen == 1 && templ.mbmaxlen != 1 || templ.is_virtual && templ.mysql_col_len > len {
                dest[len..templ.mysql_col_len].fill(0x20);
            }
        }
        _ => dest[..len].copy_from_slice(data),
    }
    true
}
