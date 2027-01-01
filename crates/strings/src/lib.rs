// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, strings/ctype*.cc and sql-common/sql_string.cc.

//! Character sets, collations, and strings that have one.
//!
//! A collation is a `&'static CharsetInfo`, found by `find_by_id` or `find_by_name`, or one of the `my_charset_*`. Text is
//! `&[u8]`, never `str`. What MySQL calls through `cs->cset` and `cs->coll` are methods with the same names:
//!
//! - characters: `mb_wc`, `wc_mb`, `ismbchar`, `mbcharlen`, `numchars`, `charpos`, `well_formed_len`, `lengthsp`, `mb_ctype`;
//!   `isspace` and its kind for one byte
//! - comparison: `strnncollsp` for values, `strnncoll` for prefixes, `strcasecmp` for names; less than 0, 0 or more than 0
//! - `hash_sort` (start with `nr1 = 1, nr2 = 4`), `strnxfrm` with `strnxfrmlen` (sort keys)
//! - `LIKE`: `wildcmp` (0 is a match), `like_range`, `my_is_prefixidx_cand`; search: `strstr`
//! - case: `caseup`, `casedn` change a `Vec<u8>`; `caseup_str`, `casedn_str` are for names
//! - numbers: `strntol`, `strntoul`, `strntoll`, `strntoull`, `strntod`, `strtoll10`, `strntoull10rnd`, `longlong10_to_str`,
//!   `scan`, `fill`
//! - conversion: `my_convert` into a slice, `copy_and_convert` behind the content of a vector; `SqlString::copy_converted`
//!
//! `mb_wc` and `wc_mb` give a number of bytes, or a code that is not positive: `MY_CS_ILSEQ`, `MY_CS_ILUNI`, `MY_CS_TOOSMALL`.
//!
//! Ported so far are the collations of `binary`, `utf8mb4`, `utf8mb3`, `latin1`, `ascii` and the other 8-bit character sets
//! but tis620, `latin2_czech_cs` and `cp1250_czech_cs`. The others are in the registry with all their fields, and an
//! operation on them panics with `not yet implemented`.

mod charset_info;
#[rustfmt::skip]
#[allow(non_upper_case_globals)] // the names of MySQL
mod charset_list;
mod ctype;
mod ctype_filename;
mod ctype_latin1;
mod ctype_mb;
mod ctype_simple;
mod ctype_uca;
mod ctype_ucs2;
mod ctype_utf8;
mod my_decimal;
mod printable;
mod sql_string;
mod tables;

pub use charset_info::*;
pub use charset_list::{
    my_charset_bin, my_charset_filename, my_charset_latin1, my_charset_latin1_bin, my_charset_utf8mb3_bin,
    my_charset_utf8mb3_general_ci, my_charset_utf8mb3_tolower_ci, my_charset_utf8mb3_unicode_ci,
    my_charset_utf8mb4_0900_ai_ci, my_charset_utf8mb4_0900_bin, my_charset_utf8mb4_bin, my_charset_utf8mb4_general_ci,
    my_charset_utf32_unicode_ci,
};
pub use ctype::*;
pub use my_decimal::{my_decimal2string, str_set_decimal, str2my_decimal};
pub use printable::convert_to_printable;
pub use sql_string::{SqlString, needs_conversion, needs_conversion_on_storage, sortcmp, stringcmp};
