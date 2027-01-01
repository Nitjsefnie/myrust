// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/myisam/mi_key.cc.

//! Keys from rows, from the server's key buffers, and back into rows.

use crate::mi_dynrec::blob_length;
use crate::myisamdef::*;
use errors::HaError;
use handler::*;
use strings::CharsetInfo;

/// `FIX_LENGTH`: no more than `char_length` letters of a text.
fn fix_length(cs: Option<&CharsetInfo>, text: &[u8], char_length: usize) -> usize {
    match cs {
        Some(cs) if text.len() > char_length => cs.charpos(text, char_length).min(text.len()),
        _ => char_length.min(text.len()),
    }
}

/// How many letters a part of a key has at most.
fn char_length(seg: &HaKeyseg, is_ft: bool, length: usize) -> usize {
    match seg.charset {
        Some(cs) if !is_ft && cs.mbmaxlen > 1 => length / cs.mbmaxlen as usize,
        _ => length,
    }
}

/// A text behind its length.
fn store_text(key: &mut [u8], end: &mut usize, seg: &HaKeyseg, text: &[u8], is_ft: bool) {
    let length = fix_length(seg.charset, text, char_length(seg, is_ft, seg.length));
    store_key_length(key, end, length);
    key[*end..*end + length].copy_from_slice(&text[..length]);
    *end += length;
}

/// A text of fixed length, filled with spaces.
fn store_fixed(key: &mut [u8], end: &mut usize, seg: &HaKeyseg, text: &[u8], is_ft: bool) {
    let to = &mut key[*end..*end + text.len()];
    let length = fix_length(seg.charset, text, char_length(seg, is_ft, text.len()));
    to[..length].copy_from_slice(&text[..length]);
    if length < to.len() {
        seg.charset
            .expect("only a text is cut")
            .fill(&mut to[length..], b' '.into());
    }
    *end += text.len();
}

/// The text without the spaces that the key leaves out.
fn trimmed<'a>(seg: &HaKeyseg, text: &'a [u8]) -> &'a [u8] {
    match seg.charset {
        _ if seg.key_type == NUM => &text[text.iter().take_while(|&&c| c == b' ').count()..],
        Some(cs) => &text[..cs.lengthsp(text)],
        None => text,
    }
}

/// `get_rec_bits`, `set_rec_bits`: the odd bits of BIT among the NULL bits.
fn get_rec_bits(record: &[u8], seg: &HaKeyseg) -> u8 {
    let bytes = u16::from(record[seg.bit_pos]) | u16::from(*record.get(seg.bit_pos + 1).unwrap_or(&0)) << 8;
    (bytes >> seg.bit_start & ((1 << seg.bit_length) - 1)) as u8
}

fn set_rec_bits(record: &mut [u8], seg: &HaKeyseg, bits: u8) {
    let mask = ((1_u16 << seg.bit_length) - 1) << seg.bit_start;
    let bits = u16::from(bits) << seg.bit_start;
    let [low, high] = mask.to_le_bytes();
    let [low_bits, high_bits] = bits.to_le_bytes();
    let byte = &mut record[seg.bit_pos];
    *byte = *byte & !low | low_bits;
    if high != 0 {
        let byte = &mut record[seg.bit_pos + 1];
        *byte = *byte & !high | high_bits;
    }
}

impl MyisamShare {
    /// `_mi_make_key`: the key of a row, and behind it the pointer to the row. Gives the length without the pointer.
    pub fn make_key(&self, keyinfo: &MiKeydef, key: &mut [u8], record: &Record, filepos: u64) -> usize {
        let is_ft = keyinfo.has(HA_FULLTEXT);
        let mut end = 0;
        for seg in keyinfo.segs() {
            if seg.null_bit != 0 {
                let is_null = record.buf[seg.null_pos] & seg.null_bit != 0;
                key[end] = u8::from(!is_null);
                end += 1;
                if is_null {
                    continue;
                }
            }
            let pos = &record.buf[seg.start..];
            if seg.key_type == BIT {
                let mut length = seg.length;
                if seg.bit_length != 0 {
                    key[end] = get_rec_bits(&record.buf, seg);
                    end += 1;
                    length -= 1;
                }
                key[end..end + length].copy_from_slice(&pos[..length]);
                end += length;
            } else if seg.flag & HA_SPACE_PACK != 0 {
                store_text(key, &mut end, seg, trimmed(seg, &pos[..seg.length]), is_ft);
            } else if seg.flag & HA_VAR_LENGTH_PART != 0 {
                let pack_length = if seg.bit_start == 1 { 1 } else { 2 };
                let length = blob_length(&pos[..pack_length]).min(seg.length);
                store_text(key, &mut end, seg, &pos[pack_length..pack_length + length], is_ft);
            } else if seg.flag & HA_BLOB_PART != 0 {
                let length = blob_length(&pos[..seg.bit_start.into()]).min(seg.length);
                store_text(key, &mut end, seg, &record.blobs[seg.blob][..length], is_ft);
            } else if seg.flag & HA_SWAP_KEY != 0 {
                let to = &mut key[end..end + seg.length];
                let is_nan = match seg.key_type {
                    FLOAT => f32::from_le_bytes(pos[..4].try_into().expect("four bytes")).is_nan(),
                    DOUBLE => f64::from_le_bytes(pos[..8].try_into().expect("eight bytes")).is_nan(),
                    _ => false,
                };
                if is_nan {
                    to.fill(0);
                } else {
                    to.iter_mut()
                        .zip(pos[..seg.length].iter().rev())
                        .for_each(|(to, from)| *to = *from);
                }
                end += seg.length;
            } else {
                store_fixed(key, &mut end, seg, &pos[..seg.length], is_ft);
            }
        }
        self.dpointer(&mut key[end..end + self.base.rec_reflength], filepos);
        end
    }

    /// `_mi_pack_key`: the key that is searched for, from the server's form `old`. Gives its length and how many parts it has.
    pub fn pack_key(
        &self,
        keyinfo: &MiKeydef,
        key: &mut [u8],
        mut old: &[u8],
        mut keypart_map: KeyPartMap,
    ) -> (usize, usize) {
        let is_ft = keyinfo.has(HA_FULLTEXT);
        if keyinfo.key_alg == HA_KEY_ALG_RTREE {
            keypart_map = (1 << (2 * SPDIMS)) - 1;
        }
        let (mut end, mut used) = (0, 0);
        for seg in keyinfo.segs() {
            if keypart_map == 0 {
                break;
            }
            keypart_map >>= 1;
            used += 1;
            let has_length = seg.flag & (HA_VAR_LENGTH_PART | HA_BLOB_PART) != 0;
            if seg.null_bit != 0 {
                key[end] = 1 - old[0];
                end += 1;
                old = &old[1..];
                if key[end - 1] == 0 {
                    old = &old[(seg.length + if has_length { 2 } else { 0 }).min(old.len())..];
                    continue;
                }
            }
            if seg.flag & HA_SPACE_PACK != 0 {
                let text = &old[..seg.length];
                let text = if seg.key_type == BINARY {
                    text
                } else {
                    trimmed(seg, text)
                };
                store_text(key, &mut end, seg, text, is_ft);
            } else if has_length {
                let length = blob_length(&old[..2]).min(seg.length);
                store_text(key, &mut end, seg, &old[2..2 + length], is_ft);
                old = &old[2..];
            } else if seg.flag & HA_SWAP_KEY != 0 {
                let from = old[..seg.length].iter().rev();
                key[end..end + seg.length]
                    .iter_mut()
                    .zip(from)
                    .for_each(|(to, from)| *to = *from);
                end += seg.length;
            } else {
                store_fixed(key, &mut end, seg, &old[..seg.length], is_ft);
            }
            old = &old[seg.length.min(old.len())..];
        }
        (end, used)
    }

    /// `_mi_put_key_in_record`: `None` if the key is broken.
    pub fn put_key_in_record(
        &self,
        keyinfo: &MiKeydef,
        key: &[u8],
        unpack_blobs: bool,
        record: &mut Record,
    ) -> Option<()> {
        let mut pos = 0;
        for seg in keyinfo.segs() {
            let buf = &mut record.buf;
            if seg.null_bit != 0 {
                pos += 1;
                if *key.get(pos - 1)? == 0 {
                    buf[seg.null_pos] |= seg.null_bit;
                    continue;
                }
                buf[seg.null_pos] &= !seg.null_bit;
            }
            let mut length = seg.length;
            if seg.key_type == BIT {
                if seg.bit_length != 0 {
                    set_rec_bits(buf, seg, *key.get(pos)?);
                    pos += 1;
                    length -= 1;
                }
                buf[seg.start..seg.start + length].copy_from_slice(key.get(pos..pos + length)?);
                pos += length;
                continue;
            }
            if seg.has_length() {
                if key.len() < pos + get_pack_length(usize::from(*key.get(pos)?)) {
                    return None;
                }
                length = get_key_length(key, &mut pos);
                if length > seg.length {
                    return None;
                }
            }
            let value = key.get(pos..pos + length)?;
            pos += length;
            if seg.flag & HA_SPACE_PACK != 0 {
                let to = &mut buf[seg.start..seg.start + seg.length];
                if seg.key_type == NUM {
                    let (spaces, number) = to.split_at_mut(seg.length - length);
                    spaces.fill(b' ');
                    number.copy_from_slice(value);
                } else {
                    to[..length].copy_from_slice(value);
                    if let Some(cs) = seg.charset {
                        cs.fill(&mut to[length..], b' '.into());
                    }
                }
            } else if seg.flag & HA_VAR_LENGTH_PART != 0 {
                let pack_length = if seg.bit_start == 1 { 1 } else { 2 };
                let to = &mut buf[seg.start..];
                to[..pack_length].copy_from_slice(&length.to_le_bytes()[..pack_length]);
                to[pack_length..pack_length + length].copy_from_slice(value);
            } else if seg.flag & HA_BLOB_PART != 0 {
                if unpack_blobs {
                    let pack_length = usize::from(seg.bit_start);
                    buf[seg.start..seg.start + pack_length].copy_from_slice(&length.to_le_bytes()[..pack_length]);
                    let blob = &mut record.blobs[seg.blob];
                    blob.clear();
                    blob.extend_from_slice(value);
                }
            } else if seg.flag & HA_SWAP_KEY != 0 {
                let to = &mut buf[seg.start..seg.start + length];
                to.iter_mut().rev().zip(value).for_each(|(to, from)| *to = *from);
            } else {
                buf[seg.start..seg.start + length].copy_from_slice(value);
            }
        }
        Some(())
    }

    /// `retrieve_auto_increment`: the value of a row, 0 if it is negative.
    pub fn retrieve_auto_increment(&self, record: &Record) -> u64 {
        let seg = &self.keyinfo[self.base.auto_key - 1].seg[0];
        let bytes = &record.buf[seg.start..seg.start + seg.length.min(8)];
        let unsigned = blob_length(bytes) as u64;
        let positive = |f: f64| if f < 0.0 { 0 } else { f as u64 };
        match seg.key_type {
            INT8 | SHORT_INT | INT24 | LONG_INT | LONGLONG => {
                let unused = 64 - 8 * bytes.len() as u32;
                ((unsigned << unused) as i64 >> unused).max(0) as u64
            }
            BINARY => bytes[0].into(),
            USHORT_INT | UINT24 | ULONG_INT | ULONGLONG => unsigned,
            FLOAT => positive(f32::from_bits(unsigned as u32).into()),
            DOUBLE => positive(f64::from_bits(unsigned)),
            _ => 0,
        }
    }
}

impl MiInfo {
    /// `_mi_read_key_record`: a row of the columns that the index has.
    pub fn read_key_record(&mut self, s: &MyisamShare, record: &mut Record) -> HaResult<()> {
        let keyinfo = usize::try_from(self.lastinx).map_err(|_| HaError::WRONG_INDEX)?;
        let key = &self.lastkey[..self.lastkey_length];
        if s.put_key_in_record(&s.keyinfo[keyinfo], key, true, record).is_none() {
            return Err(self.crashed());
        }
        self.update |= HA_STATE_AKTIV;
        Ok(())
    }
}
