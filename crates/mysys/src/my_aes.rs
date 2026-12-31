// Copyright (c) 2012, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, mysys/my_aes.cc, mysys/my_aes_openssl.cc, mysys/my_kdf.cc.

//! AES with a key of any length, in the modes of `block_encryption_mode`, and the functions that derive a key.

use aes::cipher::{Array, BlockCipherDecrypt, BlockCipherEncrypt, KeyInit};
use aes::{Aes128, Aes192, Aes256};
use sha2::{Digest, Sha512};

/// `MY_AES_BLOCK_SIZE`, `MY_AES_IV_SIZE`
pub const MY_AES_BLOCK_SIZE: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Ecb,
    Cbc,
    Cfb1,
    Cfb8,
    Cfb128,
    Ofb,
}

/// `my_aes_opmode`: the place of a mode in `my_aes_opmode_names`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MyAesOpmode(pub u32);

impl MyAesOpmode {
    fn mode(self) -> Mode {
        [Mode::Ecb, Mode::Cbc, Mode::Cfb1, Mode::Cfb8, Mode::Cfb128, Mode::Ofb][self.0 as usize / 3]
    }

    /// `my_aes_opmode_key_sizes`, in bytes.
    pub fn key_size(self) -> usize {
        [16, 24, 32][self.0 as usize % 3]
    }

    /// `my_aes_needs_iv`
    pub fn needs_iv(self) -> bool {
        self.mode() != Mode::Ecb
    }

    fn has_padding(self) -> bool {
        matches!(self.mode(), Mode::Ecb | Mode::Cbc)
    }

    /// `my_aes_get_size`: how long the encrypted text is.
    pub fn get_size(self, source_length: u64) -> u64 {
        let block = MY_AES_BLOCK_SIZE as u64;
        if self.has_padding() {
            (source_length / block + 1) * block
        } else {
            source_length
        }
    }
}

type Block = [u8; MY_AES_BLOCK_SIZE];

enum Cipher {
    Aes128(Box<Aes128>),
    Aes192(Box<Aes192>),
    Aes256(Box<Aes256>),
}

impl Cipher {
    fn new(key: &[u8]) -> Cipher {
        let expect = "the key has the length of the mode";
        match key.len() {
            16 => Cipher::Aes128(Box::new(Aes128::new_from_slice(key).expect(expect))),
            24 => Cipher::Aes192(Box::new(Aes192::new_from_slice(key).expect(expect))),
            _ => Cipher::Aes256(Box::new(Aes256::new_from_slice(key).expect(expect))),
        }
    }

    fn encrypt(&self, block: Block) -> Block {
        let mut b = Array::from(block);
        match self {
            Cipher::Aes128(c) => c.encrypt_block(&mut b),
            Cipher::Aes192(c) => c.encrypt_block(&mut b),
            Cipher::Aes256(c) => c.encrypt_block(&mut b),
        }
        b.into()
    }

    fn decrypt(&self, block: Block) -> Block {
        let mut b = Array::from(block);
        match self {
            Cipher::Aes128(c) => c.decrypt_block(&mut b),
            Cipher::Aes192(c) => c.decrypt_block(&mut b),
            Cipher::Aes256(c) => c.decrypt_block(&mut b),
        }
        b.into()
    }
}

fn xor(a: Block, b: &[u8]) -> Block {
    let mut out = a;
    out.iter_mut().zip(b).for_each(|(a, b)| *a ^= b);
    out
}

/// The modes in which the cipher makes a stream that the text is combined with.
fn stream(cipher: &Cipher, mode: Mode, iv: Block, text: &[u8], encrypts: bool) -> Vec<u8> {
    let mut register = iv;
    let mut out = Vec::with_capacity(text.len());
    match mode {
        Mode::Cfb1 => {
            for &byte in text {
                let mut made = 0;
                for bit in (0..8).rev() {
                    let input = byte >> bit & 1;
                    let output = input ^ cipher.encrypt(register)[0] >> 7;
                    made |= output << bit;
                    let next = if encrypts { output } else { input };
                    register = (u128::from_be_bytes(register) << 1 | next as u128).to_be_bytes();
                }
                out.push(made);
            }
        }
        Mode::Cfb8 => {
            for &byte in text {
                let output = byte ^ cipher.encrypt(register)[0];
                out.push(output);
                let next = if encrypts { output } else { byte };
                register = (u128::from_be_bytes(register) << 8 | next as u128).to_be_bytes();
            }
        }
        _ => {
            for part in text.chunks(MY_AES_BLOCK_SIZE) {
                let key = cipher.encrypt(register);
                let made = xor(key, part);
                out.extend_from_slice(&made[..part.len()]);
                let next = if encrypts { &made } else { part };
                register = if mode == Mode::Ofb { key } else { xor([0; 16], next) };
            }
        }
    }
    out
}

/// `my_aes_encrypt`. `iv` is read where the mode needs one.
pub fn my_aes_encrypt(source: &[u8], key: &[u8], mode: MyAesOpmode, iv: &Block) -> Vec<u8> {
    let cipher = Cipher::new(key);
    if !mode.has_padding() {
        return stream(&cipher, mode.mode(), *iv, source, true);
    }
    let padding = MY_AES_BLOCK_SIZE - source.len() % MY_AES_BLOCK_SIZE;
    let mut out = source.to_vec();
    out.resize(source.len() + padding, padding as u8);
    let mut last = *iv;
    for block in out.as_chunks_mut::<16>().0 {
        let input = if mode.mode() == Mode::Cbc {
            xor(*block, &last)
        } else {
            *block
        };
        *block = cipher.encrypt(input);
        last = *block;
    }
    out
}

/// `my_aes_decrypt`. `None`: it is no text encrypted so.
pub fn my_aes_decrypt(source: &[u8], key: &[u8], mode: MyAesOpmode, iv: &Block) -> Option<Vec<u8>> {
    let cipher = Cipher::new(key);
    if !mode.has_padding() {
        return Some(stream(&cipher, mode.mode(), *iv, source, false));
    }
    let (blocks, rest) = source.as_chunks::<16>();
    if blocks.is_empty() || !rest.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(source.len());
    let mut last = *iv;
    for &block in blocks {
        let made = cipher.decrypt(block);
        out.extend_from_slice(&if mode.mode() == Mode::Cbc {
            xor(made, &last)
        } else {
            made
        });
        last = block;
    }
    let padding = *out.last()? as usize;
    let end = out.len().checked_sub(padding)?;
    let is_padding = (1..=MY_AES_BLOCK_SIZE).contains(&padding) && out[end..].iter().all(|&b| b as usize == padding);
    out.truncate(end);
    is_padding.then_some(out)
}

/// `my_aes_create_key`: a key of any length folded into one of `size` bytes.
pub fn my_aes_create_key(key: &[u8], size: usize) -> Vec<u8> {
    let mut out = vec![0; size];
    for (i, &byte) in key.iter().enumerate() {
        out[i % size] ^= byte;
    }
    out
}

/// `create_kdf_key`: the name of the function, the salt, and the info or the number of iterations.
pub fn create_kdf_key(key: &[u8], size: usize, name: &[u8], salt: &[u8], info: &[u8], iterations: u32) -> Vec<u8> {
    let mut out = Vec::new();
    if name == b"hkdf" {
        let prk = hmac_sha512(if salt.is_empty() { &[0; 64] } else { salt }, &[key]);
        // One block of SHA-512 is longer than any key.
        out.extend_from_slice(&hmac_sha512(&prk, &[info, &[1]]));
    } else {
        let mut u = hmac_sha512(key, &[salt, &1u32.to_be_bytes()]);
        let mut sum = u;
        for _ in 1..iterations {
            u = hmac_sha512(key, &[&u]);
            sum.iter_mut().zip(u).for_each(|(a, b)| *a ^= b);
        }
        out.extend_from_slice(&sum);
    }
    out.truncate(size);
    out
}

fn hmac_sha512(key: &[u8], message: &[&[u8]]) -> [u8; 64] {
    let mut block = [0; 128];
    if key.len() > block.len() {
        block[..64].copy_from_slice(&Sha512::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha512::new_with_prefix(block.map(|b| b ^ 0x36));
    message.iter().for_each(|part| inner.update(part));
    let mut outer = Sha512::new_with_prefix(block.map(|b| b ^ 0x5c));
    outer.update(inner.finalize());
    outer.finalize().into()
}
