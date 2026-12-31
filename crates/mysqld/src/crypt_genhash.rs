// Copyright (c) 2012, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, mysys/crypt_genhash_impl.cc.

//! The SHA-256 variant of `crypt`, with a salt of 20 characters.

use sha2::{Digest, Sha256};

pub const CRYPT_SALT_LENGTH: usize = 20;
const MIXCHARS: usize = 32;

pub(crate) fn sha256(parts: &[&[u8]]) -> [u8; 32] {
    let mut ctx = Sha256::new();
    for part in parts {
        ctx.update(part);
    }
    ctx.finalize().into()
}

/// `my_crypt_genhash`, the 43 characters of the digest alone.
pub fn my_crypt_genhash(plaintext: &[u8], salt: &[u8], rounds: u32) -> Vec<u8> {
    let salt = &salt[..salt.len().min(CRYPT_SALT_LENGTH)];
    let n = plaintext.len();
    let b = sha256(&[plaintext, salt, plaintext]);
    let mut ctx = Sha256::new();
    ctx.update(plaintext);
    ctx.update(salt);
    let mut left = n;
    while left > MIXCHARS {
        ctx.update(b);
        left -= MIXCHARS;
    }
    ctx.update(&b[..left]);
    let mut bits = n;
    while bits > 0 {
        ctx.update(if bits & 1 != 0 { &b[..] } else { plaintext });
        bits >>= 1;
    }
    let a: [u8; 32] = ctx.finalize().into();

    let mut ctx = Sha256::new();
    for _ in 0..n {
        ctx.update(plaintext);
    }
    let dp: [u8; 32] = ctx.finalize().into();
    let p: Vec<u8> = dp.iter().copied().cycle().take(n).collect();
    let mut ctx = Sha256::new();
    for _ in 0..16 + u32::from(a[0]) {
        ctx.update(salt);
    }
    let ds: [u8; 32] = ctx.finalize().into();
    let s: Vec<u8> = ds.iter().copied().cycle().take(salt.len()).collect();

    let mut c = a;
    for i in 0..rounds {
        let mut ctx = Sha256::new();
        ctx.update(if i & 1 != 0 { &p[..] } else { &c[..] });
        if i % 3 != 0 {
            ctx.update(&s);
        }
        if i % 7 != 0 {
            ctx.update(&p);
        }
        ctx.update(if i & 1 != 0 { &c[..] } else { &p[..] });
        c = ctx.finalize().into();
    }

    const B64T: &[u8; 64] = b"./0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    let mut out = Vec::with_capacity(43);
    let mut b64 = |b2: u8, b1: u8, b0: u8, n: usize| {
        let mut w = u32::from(b2) << 16 | u32::from(b1) << 8 | u32::from(b0);
        for _ in 0..n {
            out.push(B64T[(w & 63) as usize]);
            w >>= 6;
        }
    };
    let (mut i, mut j, mut k) = (0, 10, 20);
    for _ in 0..10 {
        b64(c[i], c[j], c[k], 4);
        (i, j, k) = (k + 1, i + 1, j + 1);
    }
    b64(0, c[31], c[30], 3);
    out
}
