// Copyright (c) 1996, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/include/data0type.h, storage/innobase/include/data0type.ic,
// storage/innobase/data/data0type.cc.
//! Types of columns: InnoDB's main type and the "precise type", which carries MySQL's type, flags and collation.

use crate::mach0data::*;
use crate::rem0cmp::charsets;

pub const DATA_MISSING: u8 = 0;
pub const DATA_VARCHAR: u8 = 1;
pub const DATA_CHAR: u8 = 2;
pub const DATA_FIXBINARY: u8 = 3;
pub const DATA_BINARY: u8 = 4;
pub const DATA_BLOB: u8 = 5;
pub const DATA_INT: u8 = 6;
pub const DATA_SYS_CHILD: u8 = 7;
pub const DATA_SYS: u8 = 8;
pub const DATA_FLOAT: u8 = 9;
pub const DATA_DOUBLE: u8 = 10;
pub const DATA_DECIMAL: u8 = 11;
pub const DATA_VARMYSQL: u8 = 12;
pub const DATA_MYSQL: u8 = 13;
pub const DATA_GEOMETRY: u8 = 14;
pub const DATA_POINT: u8 = 15;
pub const DATA_VAR_POINT: u8 = 16;

pub const DATA_ENGLISH: u32 = 4;
pub const DATA_ERROR: u32 = 111;
pub const DATA_MYSQL_TYPE_MASK: u32 = 255;
pub const DATA_MYSQL_TRUE_VARCHAR: u32 = 15;
pub const DATA_MYSQL_BINARY_CHARSET_COLL: u32 = 63;

pub const DATA_ROW_ID: u32 = 0;
pub const DATA_ROW_ID_LEN: usize = 6;
pub const DATA_TRX_ID: u32 = 1;
pub const DATA_TRX_ID_LEN: usize = 6;
pub const DATA_ROLL_PTR: u32 = 2;
pub const DATA_ROLL_PTR_LEN: usize = 7;
pub const DATA_N_SYS_COLS: usize = 3;
pub const DATA_ITT_N_SYS_COLS: usize = 2;
pub const DATA_SYS_PRTYPE_MASK: u32 = 0xF;

pub const DATA_NOT_NULL: u32 = 256;
pub const DATA_UNSIGNED: u32 = 512;
pub const DATA_BINARY_TYPE: u32 = 1024;
pub const DATA_GIS_MBR: u32 = 2048;
pub const DATA_LONG_TRUE_VARCHAR: u32 = 4096;
pub const DATA_VIRTUAL: u32 = 8192;
pub const DATA_MULTI_VALUE: u32 = 16384;
pub const DATA_NEW_ORDER_NULL_TYPE_BUF_SIZE: usize = 6;
pub const DATA_MBR_LEN: usize = 32;
pub const DATA_POINT_LEN: usize = 25;
pub const CHAR_COLL_MASK: u32 = 32767;

pub fn DATA_GEOMETRY_MTYPE(mtype: u8) -> bool {
    matches!(mtype, DATA_GEOMETRY | DATA_POINT | DATA_VAR_POINT)
}

#[inline]
pub fn DATA_LARGE_MTYPE(mtype: u8) -> bool {
    matches!(mtype, DATA_BLOB | DATA_VAR_POINT | DATA_GEOMETRY)
}

/// Whether a column can be longer than 255 bytes, so that its length may take two bytes in a record.
#[inline]
pub fn DATA_BIG_LEN_MTYPE(len: u32, mtype: u8) -> bool {
    len > 255 || DATA_LARGE_MTYPE(mtype)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct dtype_t {
    pub prtype: u32,
    pub mtype: u8,
    pub mbminlen: u8,
    pub mbmaxlen: u8,
    pub len: u32,
}

impl dtype_t {
    /// `dtype_set`
    pub fn new(mtype: u8, prtype: u32, len: u32) -> Self {
        let (mbminlen, mbmaxlen) = dtype_get_mblen(mtype, prtype);
        dtype_t {
            prtype,
            mtype,
            mbminlen,
            mbmaxlen,
            len,
        }
    }

    #[inline]
    pub fn is_nullable(&self) -> bool {
        self.prtype & DATA_NOT_NULL == 0
    }

    pub fn is_virtual(&self) -> bool {
        self.prtype & DATA_VIRTUAL != 0
    }

    #[inline]
    pub fn is_big(&self) -> bool {
        DATA_BIG_LEN_MTYPE(self.len, self.mtype)
    }

    /// `dtype_get_fixed_size_low`: 0 if the length varies. `CHAR(n)` of a character set with characters of
    /// different lengths varies in the COMPACT format only.
    pub fn get_fixed_size(&self, comp: bool) -> usize {
        match self.mtype {
            DATA_SYS | DATA_CHAR | DATA_FIXBINARY | DATA_INT | DATA_FLOAT | DATA_DOUBLE | DATA_POINT => {
                self.len as usize
            }
            DATA_MYSQL if self.prtype & DATA_BINARY_TYPE != 0 || !comp || self.mbminlen == self.mbmaxlen => {
                self.len as usize
            }
            _ => 0,
        }
    }

    pub fn get_min_size(&self) -> usize {
        match self.mtype {
            DATA_SYS | DATA_CHAR | DATA_FIXBINARY | DATA_INT | DATA_FLOAT | DATA_DOUBLE | DATA_POINT => {
                self.len as usize
            }
            DATA_MYSQL if self.prtype & DATA_BINARY_TYPE != 0 || self.mbminlen == self.mbmaxlen => self.len as usize,
            DATA_MYSQL => self.len as usize * self.mbminlen as usize / self.mbmaxlen as usize,
            _ => 0,
        }
    }

    pub fn get_max_size(&self) -> usize {
        if DATA_LARGE_MTYPE(self.mtype) {
            usize::MAX
        } else {
            self.len as usize
        }
    }

    pub fn charset_coll(&self) -> u32 {
        dtype_get_charset_coll(self.prtype)
    }

    /// `dtype_new_store_for_order_and_null_size`
    pub fn store_for_order_and_null_size(&self, buf: &mut [u8; 6], prefix_len: u32) {
        buf[0] = self.mtype;
        if self.prtype & DATA_BINARY_TYPE != 0 {
            buf[0] |= 128;
        }
        if self.prtype & DATA_MULTI_VALUE != 0 {
            buf[0] |= 64;
        }
        buf[1] = self.prtype as u8;
        let len = if prefix_len != 0 { prefix_len } else { self.len };
        mach_write_to_2(buf, 2, (len & 0xFFFF) as usize);
        mach_write_to_2(buf, 4, self.charset_coll() as usize);
        if !self.is_nullable() {
            buf[4] |= 128;
        }
    }
}

pub fn dtype_get_charset_coll(prtype: u32) -> u32 {
    prtype >> 16 & CHAR_COLL_MASK
}

pub fn dtype_form_prtype(old_prtype: u32, charset_coll: u32) -> u32 {
    old_prtype + (charset_coll << 16)
}

pub fn dtype_is_string_type(mtype: u8) -> bool {
    mtype <= DATA_BLOB || mtype == DATA_MYSQL || mtype == DATA_VARMYSQL
}

pub fn dtype_is_binary_string_type(mtype: u8, prtype: u32) -> bool {
    matches!(mtype, DATA_FIXBINARY | DATA_BINARY) || mtype == DATA_BLOB && prtype & DATA_BINARY_TYPE != 0
}

pub fn dtype_is_non_binary_string_type(mtype: u8, prtype: u32) -> bool {
    dtype_is_string_type(mtype) && !dtype_is_binary_string_type(mtype, prtype)
}

/// Shortest and longest character of the column's character set.
fn dtype_get_mblen(mtype: u8, prtype: u32) -> (u8, u8) {
    if dtype_is_string_type(mtype) {
        charsets().cset_width(dtype_get_charset_coll(prtype))
    } else {
        (0, 0)
    }
}

/// Length of the longest prefix of `s` that a prefix index on `prefix_len` bytes stores.
pub fn dtype_get_at_most_n_mbchars(typ: &dtype_t, prefix_len: usize, s: &[u8]) -> usize {
    if typ.mbminlen != typ.mbmaxlen {
        return charsets().at_most_n_mbchars(typ.charset_coll(), prefix_len / typ.mbmaxlen as usize, prefix_len, s);
    }
    prefix_len.min(s.len())
}
