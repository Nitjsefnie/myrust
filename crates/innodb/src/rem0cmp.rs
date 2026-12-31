// Copyright (c) 1994, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/rem/rem0cmp.cc.
//! Comparing keys. Collations are the server's: it hands them in once as a [`Charsets`].

use std::cmp::Ordering;
use std::sync::OnceLock;

use crate::data0data::*;
use crate::data0type::*;
use crate::dict0mem::*;
use crate::mach0data::*;
use crate::rem0rec::*;

/// What InnoDB asks of character sets. `coll` is MySQL's number of a collation.
pub trait Charsets: Send + Sync {
    /// Shortest and longest character in bytes: `innobase_get_cset_width`
    fn cset_width(&self, coll: u32) -> (u8, u8);
    /// Compares two values with trailing spaces as the collation wants: `strnncollsp`
    fn compare(&self, coll: u32, a: &[u8], b: &[u8]) -> Ordering;
    /// Whether the collation counts trailing spaces, so that those which pad a `CHAR` have to be cut off
    fn no_pad(&self, _coll: u32) -> bool {
        false
    }
    /// Bytes of the first `n_chars` characters of `s`, at most `prefix_len`: `innobase_get_at_most_n_mbchars`
    fn at_most_n_mbchars(&self, coll: u32, n_chars: usize, prefix_len: usize, s: &[u8]) -> usize;
}

/// Used until the server hands in its own: every character set is one byte wide and compared as bytes.
struct BinaryOnly;

impl Charsets for BinaryOnly {
    fn cset_width(&self, _: u32) -> (u8, u8) {
        (1, 1)
    }
    fn compare(&self, _: u32, a: &[u8], b: &[u8]) -> Ordering {
        a.cmp(b)
    }
    fn at_most_n_mbchars(&self, _: u32, _: usize, prefix_len: usize, s: &[u8]) -> usize {
        prefix_len.min(s.len())
    }
}

static CHARSETS: OnceLock<Box<dyn Charsets>> = OnceLock::new();

/// Set once, before the first table is built. False if it was set already.
pub fn charsets_init(c: Box<dyn Charsets>) -> bool {
    CHARSETS.set(c).is_ok()
}

#[inline]
pub fn charsets() -> &'static dyn Charsets {
    match CHARSETS.get() {
        Some(c) => &**c,
        None => &BinaryOnly,
    }
}

/// MySQL's type number of `CHAR`
const MYSQL_TYPE_STRING: u32 = 254;

fn innobase_mysql_cmp(prtype: u32, mut a: &[u8], mut b: &[u8]) -> Ordering {
    let (cs, coll) = (charsets(), dtype_get_charset_coll(prtype));
    if prtype & DATA_MYSQL_TYPE_MASK == MYSQL_TYPE_STRING && cs.no_pad(coll) {
        a = a.trim_suffix_spaces();
        b = b.trim_suffix_spaces();
    }
    cs.compare(coll, a, b)
}

trait TrimSpaces {
    fn trim_suffix_spaces(&self) -> &Self;
}

impl TrimSpaces for [u8] {
    /// `lengthsp`
    fn trim_suffix_spaces(&self) -> &[u8] {
        let n = self.iter().rposition(|&c| c != b' ').map_or(0, |i| i + 1);
        &self[..n]
    }
}

/// `cmp_decimal`: numbers as text, a type of old versions
fn cmp_decimal(a: &[u8], b: &[u8]) -> Ordering {
    let parts = |v: &[u8]| {
        let v = &v[v.iter().position(|&c| c != b' ').unwrap_or(v.len())..];
        let neg = v.first() == Some(&b'-');
        let v = &v[neg as usize..];
        let n = v.iter().position(|&c| c != b'+' && c != b'0').unwrap_or(v.len());
        (neg, v[n..].to_vec())
    };
    let ((an, a), (bn, b)) = (parts(a), parts(b));
    match (an, bn) {
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        _ => {
            let r = a.len().cmp(&b.len()).then_with(|| a.cmp(&b));
            if an { r.reverse() } else { r }
        }
    }
}

/// `cmp_geometry_field`: bounding boxes, by their lower corners and then the upper ones
fn cmp_geometry_field(a: &[u8], b: &[u8]) -> Ordering {
    if a.len() < 8 || b.len() < 8 {
        return Ordering::Equal;
    }
    [0, 16, 8, 24]
        .into_iter()
        .map(|o| cmp_double(&a[o..], &b[o..]))
        .find(|r| r.is_ne())
        .unwrap_or(Ordering::Equal)
}

fn cmp_double(a: &[u8], b: &[u8]) -> Ordering {
    mach_double_read(a)
        .partial_cmp(&mach_double_read(b))
        .unwrap_or(Ordering::Equal)
}

fn cmp_float(a: &[u8], b: &[u8]) -> Ordering {
    let f = |v: &[u8]| f32::from_le_bytes(v[..4].try_into().unwrap());
    f(a).partial_cmp(&f(b)).unwrap_or(Ordering::Equal)
}

/// Bytes, the shorter one padded with spaces
fn cmp_padded(a: &[u8], b: &[u8]) -> Ordering {
    let n = a.len().min(b.len());
    let rest = |v: &[u8]| v[n..].iter().map(|c| c.cmp(&b' ')).find(|r| r.is_ne());
    a[..n].cmp(&b[..n]).then_with(|| {
        rest(a)
            .or_else(|| rest(b).map(Ordering::reverse))
            .unwrap_or(Ordering::Equal)
    })
}

/// `cmp_data`: NULL comes before every value.
#[inline]
pub fn cmp_data(mtype: u8, prtype: u32, is_asc: bool, a: Option<&[u8]>, b: Option<&[u8]>) -> Ordering {
    let r = match (a, b) {
        (Some(a), Some(b)) => match mtype {
            DATA_INT | DATA_SYS_CHILD | DATA_SYS => a.cmp(b),
            DATA_FIXBINARY | DATA_BINARY => {
                if dtype_get_charset_coll(prtype) == DATA_MYSQL_BINARY_CHARSET_COLL {
                    a.cmp(b)
                } else {
                    cmp_padded(a, b)
                }
            }
            DATA_BLOB if prtype & DATA_BINARY_TYPE != 0 => a.cmp(b),
            DATA_POINT | DATA_VAR_POINT | DATA_GEOMETRY => {
                if prtype & DATA_GIS_MBR != 0 {
                    cmp_geometry_field(a, b)
                } else {
                    a.cmp(b)
                }
            }
            DATA_DECIMAL => cmp_decimal(a, b),
            DATA_DOUBLE => cmp_double(a, b),
            DATA_FLOAT => cmp_float(a, b),
            // latin1_swedish_ci
            DATA_VARCHAR | DATA_CHAR => charsets().compare(8, a, b),
            _ => innobase_mysql_cmp(prtype, a, b),
        },
        _ => a.is_some().cmp(&b.is_some()),
    };
    if is_asc { r } else { r.reverse() }
}

/// `cmp_dtuple_rec_with_match_low`: compares from field `matched` on, where the count of equal fields is left. The
/// record below which no key is, is smaller than every tuple.
#[inline]
pub fn cmp_dtuple_rec_with_match(
    tuple: &dtuple_t,
    p: &[u8],
    rec: usize,
    index: &dict_index_t,
    offsets: &Offsets,
    matched: &mut usize,
) -> Ordering {
    if *matched == 0 {
        let rec_min = rec_get_info_bits(p, rec, offsets.comp()) & REC_INFO_MIN_REC_FLAG != 0;
        let tuple_min = tuple.info_bits & REC_INFO_MIN_REC_FLAG != 0;
        if rec_min || tuple_min {
            return match (rec_min, tuple_min) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                _ => Ordering::Less,
            };
        }
    }
    for i in *matched..tuple.n_fields_cmp {
        let typ = &tuple.fields[i].typ;
        let asc = index.is_ibuf() || index.get_field(i).is_ascending;
        let v = rec_get_nth_field(p, rec, offsets, index, i);
        let r = cmp_data(typ.mtype, typ.prtype, asc, tuple.field(i), v);
        if r.is_ne() {
            *matched = i;
            return r;
        }
    }
    *matched = tuple.n_fields_cmp;
    Ordering::Equal
}

pub fn cmp_dtuple_rec(tuple: &dtuple_t, p: &[u8], rec: usize, index: &dict_index_t, offsets: &Offsets) -> Ordering {
    cmp_dtuple_rec_with_match(tuple, p, rec, index, offsets, &mut 0)
}

/// `cmp_dtuple_is_prefix_of_rec`
pub fn cmp_dtuple_is_prefix_of_rec(
    tuple: &dtuple_t,
    p: &[u8],
    rec: usize,
    index: &dict_index_t,
    offsets: &Offsets,
) -> bool {
    tuple.n_fields() <= offsets.n_fields() && cmp_dtuple_rec(tuple, p, rec, index, offsets).is_eq()
}

/// A record for comparing: page, origin and fields
pub type rec_ref<'a> = (&'a [u8], usize, &'a Offsets);

/// `cmp_rec_rec_with_match`: two records of an index and the number of fields in which they agree
pub fn cmp_rec_rec_with_match(
    a: rec_ref<'_>,
    b: rec_ref<'_>,
    index: &dict_index_t,
    spatial_index_non_leaf: bool,
    nulls_unequal: bool,
    cmp_btree_recs: bool,
) -> (Ordering, usize) {
    if cmp_btree_recs {
        let min = |r: rec_ref<'_>| rec_get_info_bits(r.0, r.1, r.2.comp()) & REC_INFO_MIN_REC_FLAG != 0;
        if min(a) {
            return (Ordering::Less, 0);
        } else if min(b) {
            return (Ordering::Greater, 0);
        }
    }
    let n = a.2.n_fields().min(b.2.n_fields()).min(index.n_unique_in_tree());
    for i in 0..n {
        let (mut typ, mut asc) = (dtype_t::new(DATA_BINARY, 0, 0), true);
        if i == 1 && spatial_index_non_leaf {
            typ.mtype = DATA_SYS_CHILD;
        } else if !index.is_ibuf() {
            typ = index.get_col(i).typ;
            asc = index.get_field(i).is_ascending;
        }
        if i == 0 && index.is_spatial() {
            typ.prtype |= DATA_GIS_MBR;
        }
        let va = rec_get_nth_field(a.0, a.1, a.2, index, i);
        let vb = rec_get_nth_field(b.0, b.1, b.2, index, i);
        if nulls_unequal && va.is_none() && vb.is_none() {
            return (Ordering::Less, i);
        }
        let r = cmp_data(typ.mtype, typ.prtype, asc, va, vb);
        if r.is_ne() {
            return (r, i);
        }
    }
    (Ordering::Equal, n)
}

/// `cmp_rec_rec`
pub fn cmp_rec_rec(a: rec_ref<'_>, b: rec_ref<'_>, index: &dict_index_t) -> Ordering {
    cmp_rec_rec_with_match(a, b, index, false, false, true).0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cmp::Ordering::*;

    #[test]
    fn values() {
        let cases: [(u8, u32, &[u8], &[u8], Ordering); 12] = [
            (DATA_INT, 0, &[0x80, 1], &[0x7F, 9], Greater),
            (DATA_BINARY, 0, b"a", b"a  ", Equal),
            (DATA_BINARY, 0, b"a\x01", b"a", Less),
            (DATA_BINARY, 0, b"a", b"a\x01", Greater),
            (DATA_BINARY, 63 << 16, b"a", b"a ", Less),
            (DATA_BLOB, DATA_BINARY_TYPE, b"ab", b"a", Greater),
            (DATA_DOUBLE, 0, &(-1.5f64).to_le_bytes(), &1f64.to_le_bytes(), Less),
            (DATA_FLOAT, 0, &2f32.to_le_bytes(), &1f32.to_le_bytes(), Greater),
            (DATA_DECIMAL, 0, b" -12", b"-3", Less),
            (DATA_DECIMAL, 0, b"0012", b"+3", Greater),
            (DATA_DECIMAL, 0, b"-1", b"1", Less),
            (DATA_DECIMAL, 0, b"007", b"7", Equal),
        ];
        for (mtype, prtype, a, b, want) in cases {
            assert_eq!(
                cmp_data(mtype, prtype, true, Some(a), Some(b)),
                want,
                "{mtype} {a:?} {b:?}"
            );
            assert_eq!(cmp_data(mtype, prtype, false, Some(a), Some(b)), want.reverse());
        }
        assert_eq!(cmp_data(DATA_INT, 0, true, None, Some(&[])), Less);
        assert_eq!(cmp_data(DATA_INT, 0, false, None, Some(&[])), Greater);
        assert_eq!(cmp_data(DATA_INT, 0, true, None, None), Equal);
    }
}
