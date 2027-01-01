// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from mysys/checksum.cc
//! CRC-32 of zlib.
//!
//! The one `unsafe` is the call of a function compiled for PCLMULQDQ, made only after the processor was asked for it.
#![allow(unsafe_code)]

use std::sync::LazyLock;

/// Goes on from `crc`, 0 at the start.
pub fn my_checksum(crc: u32, data: &[u8]) -> u32 {
    #[cfg(target_arch = "x86_64")]
    if data.len() >= 32 && std::arch::is_x86_feature_detected!("pclmulqdq") {
        // SAFETY: the processor has the instruction set.
        let (folded, rest) = unsafe { fold(!crc, data) };
        return !go_on(go_on(0, &folded), rest);
    }
    !go_on(!crc, data)
}

fn go_on(crc: u32, data: &[u8]) -> u32 {
    static TABLE: LazyLock<[u32; 256]> = LazyLock::new(|| {
        std::array::from_fn(|i| (0..8).fold(i as u32, |c, _| if c & 1 != 0 { c >> 1 ^ 0xEDB8_8320 } else { c >> 1 }))
    });
    let table = &*TABLE;
    data.iter().fold(crc, |c, &b| table[(c as u8 ^ b) as usize] ^ c >> 8)
}

/// Sixteen bytes that have the same CRC, from 0 on, as all whole blocks of `data` have from `crc` on; and what is behind those.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "pclmulqdq")]
fn fold(crc: u32, data: &[u8]) -> ([u8; 16], &[u8]) {
    use std::arch::x86_64::{_mm_clmulepi64_si128, _mm_cvtsi32_si128, _mm_set_epi64x, _mm_xor_si128};
    let load = |b: &[u8; 16]| {
        let n = u128::from_le_bytes(*b);
        _mm_set_epi64x((n >> 64) as i64, n as i64)
    };
    let (blocks, rest) = data.as_chunks::<16>();
    let Some((first, blocks)) = blocks.split_first() else {
        return ([0; 16], data);
    };
    // x^(128+32) and x^(128-32) modulo the polynomial, their bits reversed
    let over = _mm_set_epi64x(0x0_CCAA_009E, 0x1_7519_97D0);
    let sum = blocks.iter().fold(
        _mm_xor_si128(load(first), _mm_cvtsi32_si128(crc as i32)),
        |sum, block| {
            let low = _mm_clmulepi64_si128::<0x00>(sum, over);
            let high = _mm_clmulepi64_si128::<0x11>(sum, over);
            _mm_xor_si128(_mm_xor_si128(low, high), load(block))
        },
    );
    let halves: [i64; 2] = [
        std::arch::x86_64::_mm_cvtsi128_si64(sum),
        std::arch::x86_64::_mm_cvtsi128_si64(std::arch::x86_64::_mm_unpackhi_epi64(sum, sum)),
    ];
    let mut folded = [0; 16];
    folded[..8].copy_from_slice(&halves[0].to_le_bytes());
    folded[8..].copy_from_slice(&halves[1].to_le_bytes());
    (folded, rest)
}

#[test]
fn goes_on_from_the_part_before() {
    assert_eq!(my_checksum(0, b"123456789"), 3_421_780_262);
    assert_eq!(my_checksum(my_checksum(0, b"1234"), b"56789"), 3_421_780_262);
}

#[test]
fn folds_as_the_table_goes() {
    let data: Vec<u8> = (0..300u32).map(|i| ((i * i) >> 3) as u8).collect();
    for from in 0..20 {
        for to in from..data.len() {
            for crc in [0, 0x1234_5678] {
                assert_eq!(
                    my_checksum(crc, &data[from..to]),
                    !go_on(!crc, &data[from..to]),
                    "{from} {to}"
                );
            }
        }
    }
}
