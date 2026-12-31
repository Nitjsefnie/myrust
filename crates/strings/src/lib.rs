// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, strings/ctype*.cc and sql-common/sql_string.cc.

//! Character sets, collations, and strings that have one.

mod charset_info;
#[rustfmt::skip]
#[allow(non_upper_case_globals)] // the names of MySQL
mod charset_list;
mod sql_string;

pub use charset_info::*;
pub use charset_list::{
    my_charset_bin, my_charset_filename, my_charset_latin1, my_charset_latin1_bin, my_charset_utf8mb3_bin,
    my_charset_utf8mb3_general_ci, my_charset_utf8mb3_tolower_ci, my_charset_utf8mb3_unicode_ci,
    my_charset_utf8mb4_0900_ai_ci, my_charset_utf8mb4_0900_bin, my_charset_utf8mb4_bin, my_charset_utf8mb4_general_ci,
    my_charset_utf32_unicode_ci,
};
pub use sql_string::SqlString;
