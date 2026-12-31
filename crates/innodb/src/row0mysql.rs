// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/row/row0mysql.cc, storage/innobase/include/row0mysql.h.
//! Values between MySQL's record buffer and InnoDB's stored form.

use crate::data0data::*;
use crate::data0type::*;

/// How one column lies in MySQL's record buffer
#[derive(Clone, Copy, Debug, Default)]
pub struct mysql_row_templ_t {
    pub mysql_col_offset: usize,
    pub mysql_col_len: usize,
    pub mysql_null_byte_offset: usize,
    pub mysql_null_bit_mask: u8,
    /// InnoDB's main type
    pub typ: u8,
    /// MySQL's type; `DATA_MYSQL_TRUE_VARCHAR` for a `VARCHAR` with a length in front
    pub mysql_type: u32,
    pub mysql_length_bytes: usize,
    pub mbminlen: u8,
    pub mbmaxlen: u8,
    pub is_unsigned: bool,
    pub is_virtual: bool,
}

/// Fills with spaces of the character set.
pub fn row_mysql_pad_col(mbminlen: u8, pad: &mut [u8]) {
    match mbminlen {
        2 | 4 => {
            for c in pad.chunks_exact_mut(mbminlen as usize) {
                c.fill(0);
                c[mbminlen as usize - 1] = 0x20;
            }
        }
        _ => pad.fill(0x20),
    }
}

/// Sets field `i` of the tuple from a value of MySQL's record buffer (`row_format_col`) or key buffer, where every
/// `VARCHAR` has two length bytes. A BLOB in the record buffer is a reference: its bytes come in `blob`.
pub fn row_mysql_store_col_in_innobase_format(
    tuple: &mut dtuple_t,
    i: usize,
    row_format_col: bool,
    mysql_data: &[u8],
    blob: Option<&[u8]>,
    comp: bool,
) {
    let typ = tuple.fields[i].typ;
    let mut len = mysql_data.len();
    match typ.mtype {
        DATA_INT => {
            let mut b = [0u8; 8];
            for (d, s) in b.iter_mut().zip(mysql_data.iter().rev()) {
                *d = *s;
            }
            if typ.prtype & DATA_UNSIGNED == 0 {
                b[0] ^= 128;
            }
            return tuple.set_field(i, Some(&b[..len]));
        }
        DATA_VARCHAR | DATA_VARMYSQL | DATA_BINARY => {
            if typ.prtype & DATA_MYSQL_TYPE_MASK == DATA_MYSQL_TRUE_VARCHAR {
                let two = !row_format_col || typ.prtype & DATA_LONG_TRUE_VARCHAR != 0;
                let (n, len) = if two {
                    (2, u16::from_le_bytes([mysql_data[0], mysql_data[1]]) as usize)
                } else {
                    (1, mysql_data[0] as usize)
                };
                return tuple.set_field(i, Some(&mysql_data[n..n + len]));
            }
            // A type of MySQL 4: trailing spaces are not stored.
            let n = typ.mbminlen.max(1) as usize;
            let mut space = [0; 4];
            space[n - 1] = 0x20;
            len -= len % n;
            while len >= n && mysql_data[len - n..len] == space[..n] {
                len -= n;
            }
        }
        DATA_MYSQL if comp && typ.mbminlen == 1 && typ.mbmaxlen > 1 => {
            // CHAR(n) of a multi-byte character set: at least n bytes stay, so that short updates are in place.
            let n_chars = typ.len as usize / typ.mbmaxlen as usize;
            while len > n_chars && mysql_data[len - 1] == 0x20 {
                len -= 1;
            }
        }
        DATA_BLOB | DATA_GEOMETRY | DATA_POINT | DATA_VAR_POINT if row_format_col => {
            return tuple.set_field(i, Some(blob.expect("a BLOB comes with its bytes")));
        }
        _ => (),
    }
    tuple.set_field(i, Some(&mysql_data[..len]));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::row0sel::row_sel_field_store_in_mysql_format;

    #[test]
    fn there_and_back() {
        // Type, column in MySQL's buffer, value as InnoDB stores it (row0mysql.cc)
        let int = |prtype| dtype_t::new(DATA_INT, prtype, 4);
        let vc = |prtype| dtype_t::new(DATA_VARMYSQL, DATA_MYSQL_TRUE_VARCHAR | prtype, 300);
        let utf8 = dtype_t {
            mbmaxlen: 4,
            ..dtype_t::new(DATA_MYSQL, 254, 12)
        };
        let cases: [(dtype_t, &[u8], &[u8]); 7] = [
            (int(0), &[1, 0, 0, 0], &[0x80, 0, 0, 1]),
            (int(0), &[0xFF; 4], &[0x7F, 0xFF, 0xFF, 0xFF]),
            (int(DATA_UNSIGNED), &[1, 2, 3, 4], &[4, 3, 2, 1]),
            (vc(0), b"\x02ab", b"ab"),
            (vc(DATA_LONG_TRUE_VARCHAR), b"\x02\x00ab", b"ab"),
            (utf8, b"a           ", b"a  "),
            (utf8, b"\xC3\xA4\xC3\xA4 x      ", b"\xC3\xA4\xC3\xA4 x"),
        ];
        for (typ, mysql, innodb) in cases {
            let mut t = dtuple_t::new(1);
            t.fields[0].typ = typ;
            row_mysql_store_col_in_innobase_format(&mut t, 0, true, mysql, None, true);
            assert_eq!(t.field(0), Some(innodb), "{typ:?}");
            let templ = mysql_row_templ_t {
                typ: typ.mtype,
                mysql_type: typ.prtype & 255,
                mysql_col_len: mysql.len(),
                mysql_length_bytes: if typ.prtype & DATA_LONG_TRUE_VARCHAR != 0 { 2 } else { 1 },
                mbminlen: typ.mbminlen,
                mbmaxlen: typ.mbmaxlen,
                is_unsigned: typ.prtype & DATA_UNSIGNED != 0,
                ..Default::default()
            };
            let mut back = vec![0; mysql.len()];
            assert!(row_sel_field_store_in_mysql_format(&mut back, &templ, innodb));
            assert_eq!(back, mysql, "{typ:?}");
        }
    }
}
