// Copyright (c) 2011, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, mysys/my_compare.cc, include/my_compare.h.

//! Comparing keys as they lie in a page: numbers with the highest byte first, texts behind their length.

use crate::myisamdef::*;
use handler::HA_REVERSE_SORT;
use strings::CharsetInfo;

/// `ha_compare_text`
#[inline]
pub fn ha_compare_text(cs: &CharsetInfo, a: &[u8], b: &[u8], part_key: bool) -> i32 {
    if part_key {
        cs.strnncoll(a, b, true)
    } else {
        cs.strnncollsp(a, b)
    }
}

fn compare_bin(a: &[u8], b: &[u8], part_key: bool, skip_end_space: bool) -> i32 {
    let length = a.len().min(b.len());
    if let Some(i) = a[..length].iter().zip(&b[..length]).position(|(x, y)| x != y) {
        return i32::from(a[i]) - i32::from(b[i]);
    }
    if part_key && b.len() < a.len() {
        return 0;
    }
    if skip_end_space && a.len() != b.len() {
        let (rest, swap) = if a.len() < b.len() {
            (&b[length..], -1)
        } else {
            (&a[length..], 1)
        };
        return match rest.iter().find(|&&c| c != b' ') {
            None => 0,
            Some(&c) if c < b' ' => -swap,
            Some(_) => swap,
        };
    }
    a.len() as i32 - b.len() as i32
}

#[inline]
fn cmp<T: PartialOrd>(a: T, b: T) -> i32 {
    if a < b { -1 } else { i32::from(a != b) }
}

#[inline]
fn be<const N: usize>(bytes: &[u8]) -> [u8; N] {
    bytes[..N].try_into().expect("as many bytes")
}

fn int24(bytes: &[u8]) -> i32 {
    i32::from_be_bytes([bytes[0], bytes[1], bytes[2], 0]) >> 8
}

/// `HA_KEYTYPE_NUM`: numbers written as text, as tables from before MySQL 5.0 have them.
fn compare_num(a: &[u8], b: &[u8]) -> i32 {
    fn split(n: &[u8]) -> (bool, &[u8]) {
        let (negative, n) = match n {
            [b'-', rest @ ..] => (true, rest),
            n => (false, n),
        };
        let zeros = n.iter().take_while(|c| matches!(c, b'+' | b'0')).count();
        (negative, &n[zeros..])
    }
    let ((a_negative, a), (b_negative, b)) = (split(a), split(b));
    match (a_negative, b_negative) {
        (true, false) => return -1,
        (false, true) => return 1,
        _ => {}
    }
    let (a, b) = if a_negative { (b, a) } else { (a, b) };
    cmp(a.len(), b.len()) * 256 + a.iter().cmp(b.iter()) as i32
}

/// `ha_key_cmp`: `key_length` bytes of `b` with the key at the start of `a`. `nextflag` (`SEARCH_…`) says how equal ones count.
#[inline]
pub fn ha_key_cmp(segs: &[HaKeyseg], a: &[u8], b: &[u8], key_length: usize, nextflag: u32) -> i32 {
    ha_key_cmp_diff(segs, a, b, key_length, nextflag, &mut [0; 2])
}

/// The same; `diff_pos` is then the number of the part, counted from 1, in which they differ, and its place in `b`.
pub fn ha_key_cmp_diff(
    segs: &[HaKeyseg],
    a: &[u8],
    b: &[u8],
    key_length: usize,
    mut nextflag: u32,
    diff_pos: &mut [usize; 2],
) -> i32 {
    let (mut i, mut j) = (0, 0);
    let mut key_length = key_length as isize;
    let mut part = 0;
    *diff_pos = [0; 2];
    while key_length > 0 {
        let seg = &segs[part];
        let compared = seg.flag & HA_NO_SORT == 0;
        let turn = |flag: i32| if seg.flag & HA_REVERSE_SORT != 0 { -flag } else { flag };
        *diff_pos = [part + 1, j];
        if seg.null_bit != 0 {
            key_length -= 1;
            if a[i] != b[j] && compared {
                return turn(i32::from(a[i]) - i32::from(b[j]));
            }
            j += 1;
            i += 1;
            if a[i - 1] == 0 {
                // Two NULL: with a unique key they are not equal, but only the pointer tells.
                if nextflag == SEARCH_FIND | SEARCH_UPDATE {
                    nextflag = SEARCH_SAME;
                } else if nextflag & SEARCH_NULL_ARE_NOT_EQUAL != 0 {
                    return -1;
                }
                part += 1;
                continue;
            }
        }
        // A prefix ends in this part.
        let is_prefix = |left: isize| nextflag & SEARCH_PREFIX != 0 && left <= 0;
        let length = seg.length;
        let mut next_key_length = key_length - length as isize;
        let flag;
        match seg.key_type {
            TEXT | BINARY | BIT | VARTEXT1 | VARTEXT2 | VARBINARY1 | VARBINARY2 => {
                let is_text = matches!(seg.key_type, TEXT | VARTEXT1 | VARTEXT2);
                let var = !matches!(seg.key_type, TEXT | BINARY | BIT);
                let (a_length, b_length);
                if var || seg.flag & HA_SPACE_PACK != 0 {
                    let start = j;
                    a_length = get_key_length(a, &mut i);
                    b_length = get_key_length(b, &mut j);
                    next_key_length = key_length - b_length as isize - (j - start) as isize;
                } else {
                    a_length = if is_text {
                        length.min(key_length as usize)
                    } else {
                        length
                    };
                    b_length = a_length;
                }
                let (x, y) = (&a[i..i + a_length], &b[j..j + b_length]);
                flag = match compared {
                    false => 0,
                    true if is_text => {
                        ha_compare_text(seg.charset.expect("a text has one"), x, y, is_prefix(next_key_length))
                    }
                    true => compare_bin(x, y, is_prefix(next_key_length), !var && seg.flag & HA_SPACE_PACK != 0),
                };
                i += a_length;
                j += b_length;
            }
            NUM => {
                let (a_length, b_length);
                if seg.flag & HA_SPACE_PACK != 0 {
                    (a_length, b_length) = (a[i].into(), b[j].into());
                    i += 1;
                    j += 1;
                    next_key_length = key_length - b_length as isize - 1;
                } else {
                    (a_length, b_length) = (length, length);
                }
                let skip = |n: &[u8]| n.iter().take_while(|&&c| c == b' ').count();
                let (x, y) = (&a[i..i + a_length], &b[j..j + b_length]);
                flag = if compared {
                    compare_num(&x[skip(x)..], &y[skip(y)..])
                } else {
                    0
                };
                i += a_length;
                j += b_length;
            }
            END => break,
            _ => {
                let (x, y) = (&a[i..i + length], &b[j..j + length]);
                flag = match seg.key_type {
                    _ if !compared => 0,
                    INT8 => cmp(x[0] as i8, y[0] as i8),
                    SHORT_INT => cmp(i16::from_be_bytes(be(x)), i16::from_be_bytes(be(y))),
                    LONG_INT => cmp(i32::from_be_bytes(be(x)), i32::from_be_bytes(be(y))),
                    INT24 => cmp(int24(x), int24(y)),
                    LONGLONG => cmp(i64::from_be_bytes(be(x)), i64::from_be_bytes(be(y))),
                    USHORT_INT | UINT24 | ULONG_INT | ULONGLONG => cmp(mi_korr(x), mi_korr(y)),
                    FLOAT => cmp(f32::from_be_bytes(be(x)), f32::from_be_bytes(be(y))),
                    DOUBLE => cmp(f64::from_be_bytes(be(x)), f64::from_be_bytes(be(y))),
                    _ => 0,
                };
                i += length;
                j += length;
            }
        }
        if flag != 0 {
            return turn(flag);
        }
        key_length = next_key_length;
        part += 1;
    }
    if segs[part].key_type != END || key_length <= 0 {
        diff_pos[0] += 1;
    }
    if nextflag & SEARCH_FIND != 0 {
        return 0;
    }
    if nextflag & (SEARCH_NO_FIND | SEARCH_LAST) != 0 {
        return if nextflag & (SEARCH_BIGGER | SEARCH_LAST) != 0 {
            -1
        } else {
            1
        };
    }
    let length = segs[part].length;
    let flag = a[i..i + length].cmp(&b[j..j + length]) as i32;
    if nextflag & SEARCH_SAME != 0 {
        flag
    } else if nextflag & SEARCH_BIGGER != 0 {
        if flag <= 0 { -1 } else { 1 }
    } else {
        if flag < 0 { -1 } else { 1 }
    }
}
