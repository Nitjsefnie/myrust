// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, mysys/ and the parts of strings/ that know no character set.

//! Decimals, dates and times, numbers as text.

#![allow(non_snake_case, non_upper_case_globals)] // functions and tables keep the names they have in MySQL

pub mod base64;
mod checksum;
pub mod decimal;
pub mod deflate;
pub mod dtoa;
pub mod int2str;
pub mod integer_digits;
pub mod my_aes;
pub mod my_decimal;
pub mod my_strtoll10;
pub mod my_systime;
pub mod my_temporal;
pub mod my_time;
pub mod sql_time;
pub mod tztime;

pub use checksum::my_checksum;
pub use my_decimal::MyDecimal;
pub use my_temporal::{DateVal, DatetimeVal, TimeVal};
pub use my_time::{MysqlTime, TimestampType};

/// `my_rand_buffer`
pub fn random_bytes<const N: usize>() -> std::io::Result<[u8; N]> {
    let mut bytes = [0; N];
    std::io::Read::read_exact(&mut std::fs::File::open("/dev/urandom")?, &mut bytes)?;
    Ok(bytes)
}
