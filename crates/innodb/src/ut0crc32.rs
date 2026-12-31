// Copyright (c) 1994, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/ut/crc32.cc, storage/innobase/include/ut0rnd.h.
//! CRC-32C, as pages, log blocks and doublewrite files have it, and InnoDB's old checksum.
//!
//! The one `unsafe` is the call of a function compiled for SSE 4.2, made only after the processor was asked for it.
#![allow(unsafe_code)]

const POLY: u32 = 0x82F6_3B78;

const fn tables() -> [[u32; 256]; 8] {
    let mut t = [[0u32; 256]; 8];
    let mut n = 0;
    while n < 256 {
        let mut c = n as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 { POLY ^ (c >> 1) } else { c >> 1 };
            k += 1;
        }
        t[0][n] = c;
        n += 1;
    }
    let mut n = 0;
    while n < 256 {
        let mut c = t[0][n];
        let mut k = 1;
        while k < 8 {
            c = t[0][(c & 0xFF) as usize] ^ (c >> 8);
            t[k][n] = c;
            k += 1;
        }
        n += 1;
    }
    t
}

static TABLES: [[u32; 256]; 8] = tables();

#[inline]
fn crc32_64_sw(crc: u32, data: u64) -> u32 {
    let i = crc as u64 ^ data;
    let mut r = 0;
    for (k, t) in TABLES.iter().rev().enumerate() {
        r ^= t[(i >> (8 * k)) as usize & 0xFF];
    }
    r
}

#[inline]
fn crc32_8_sw(crc: u32, b: u8) -> u32 {
    TABLES[0][(crc as u8 ^ b) as usize] ^ (crc >> 8)
}

fn crc32_sw(buf: &[u8]) -> u32 {
    let (words, rest) = buf.as_chunks::<8>();
    let crc = words
        .iter()
        .fold(u32::MAX, |c, w| crc32_64_sw(c, u64::from_le_bytes(*w)));
    !rest.iter().fold(crc, |c, b| crc32_8_sw(c, *b))
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse4.2")]
fn crc32_hw(buf: &[u8]) -> u32 {
    use std::arch::x86_64::{_mm_crc32_u8, _mm_crc32_u64};
    let (words, rest) = buf.as_chunks::<8>();
    let crc = words
        .iter()
        .fold(u32::MAX as u64, |c, w| _mm_crc32_u64(c, u64::from_le_bytes(*w)));
    !rest.iter().fold(crc as u32, |c, b| _mm_crc32_u8(c, *b))
}

/// `ut_crc32`
pub fn ut_crc32(buf: &[u8]) -> u32 {
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("sse4.2") {
        // SAFETY: the processor has the instruction set.
        return unsafe { crc32_hw(buf) };
    }
    crc32_sw(buf)
}

/// What versions before 5.7 wrote on little-endian machines: whole words taken in the wrong byte order.
pub fn ut_crc32_legacy_big_endian(buf: &[u8]) -> u32 {
    let (words, rest) = buf.as_chunks::<8>();
    let crc = words
        .iter()
        .fold(u32::MAX, |c, w| crc32_64_sw(c, u64::from_be_bytes(*w)));
    !rest.iter().fold(crc, |c, b| crc32_8_sw(c, *b))
}

/// `ut::hash_binary_ib`
pub fn hash_binary_ib(buf: &[u8]) -> u32 {
    buf.iter().fold(0u32, |n1, &b| {
        let n2 = b as u32;
        ((((n1 ^ n2 ^ 1653893711) << 8).wrapping_add(n1)) ^ 1463735687).wrapping_add(n2)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_values() {
        assert_eq!(ut_crc32(b"123456789"), 0xE306_9283);
        let b: Vec<u8> = (0..1000u32).map(|i| (i * 7) as u8).collect();
        for n in [0, 1, 7, 8, 9, 511, 1000] {
            assert_eq!(ut_crc32(&b[..n]), crc32_sw(&b[..n]));
        }
    }
}
