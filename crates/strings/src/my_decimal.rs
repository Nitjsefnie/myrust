// Copyright (c) 2005, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql-common/my_decimal.cc.

//! Decimals to and from text of any character set.

use mysys::MyDecimal;
use mysys::decimal::{E_DEC_FATAL_ERROR, decimal_string_size, decimal2string};
use mysys::my_decimal::{self, DecimalCheck, my_decimal_round};

use crate::charset_info::CharsetInfo;
use crate::charset_list::my_charset_latin1;
use crate::ctype::copy_and_convert;
use crate::sql_string::SqlString;

/// Writes a number as latin1 text. For a ZEROFILL column `fixed_prec` is its number of digits, `fixed_dec` of them behind the point;
/// 0 otherwise.
pub fn my_decimal2string(
    c: &mut impl DecimalCheck,
    mask: i32,
    d: &MyDecimal,
    fixed_prec: u32,
    fixed_dec: u32,
    str: &mut SqlString,
) -> i32 {
    // A point, and a zero before it if all digits are behind it.
    let length = if fixed_prec != 0 {
        (fixed_prec + (fixed_prec == fixed_dec) as u32 + 1) as usize
    } else {
        decimal_string_size(d)
    };
    let buf = str.clear();
    buf.resize(length, 0);
    let (result, length) = decimal2string(d, buf, fixed_prec as i32, fixed_dec as i32);
    buf.truncate(length);
    str.set_charset(my_charset_latin1);
    c.check_result(mask, result, d)
}

/// Writes a number, rounded to `decimals`, as text of `cs`.
pub fn str_set_decimal(
    c: &mut impl DecimalCheck,
    mask: i32,
    val: &MyDecimal,
    str: &mut SqlString,
    cs: &'static CharsetInfo,
    decimals: u32,
) {
    let mut rounded = MyDecimal::ZERO;
    let mut val = val;
    if (decimals as i32) < val.frac {
        my_decimal_round(c, E_DEC_FATAL_ERROR, val, decimals as i32, false, &mut rounded);
        val = &rounded;
    }
    if cs.is_ascii_based() {
        my_decimal2string(c, mask, val, 0, 0, str);
        str.set_charset(cs);
    } else {
        let mut tmp = SqlString::new(my_charset_latin1);
        my_decimal2string(c, mask, val, 0, 0, &mut tmp);
        str.copy_converted(tmp.as_bytes(), my_charset_latin1, cs);
    }
}

/// Reads a whole text as a number; anything but space behind the number is `E_DEC_TRUNCATED`.
pub fn str2my_decimal(
    c: &mut impl DecimalCheck,
    mask: i32,
    from: &[u8],
    charset: &CharsetInfo,
    decimal_value: &mut MyDecimal,
) -> i32 {
    if charset.mbminlen == 1 {
        return my_decimal::str2my_decimal(c, mask, from, decimal_value);
    }
    let mut tmp = Vec::new();
    copy_and_convert(&mut tmp, my_charset_latin1, from, charset);
    my_decimal::str2my_decimal(c, mask, &tmp, decimal_value)
}
