// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/heap/hp_hash.cc, storage/heap/ha_heap.cc (heap_prepare_hp_create_info), mysys/my_compare.cc (ha_key_cmp).

//! The columns of a key in a record, in a search key and in a node of a B-tree: hash numbers and comparing.

use handler::*;
use std::cmp::Ordering;
use strings::{CharsetInfo, Pad, my_charset_bin};

/// `HA_KEYSEG`
#[derive(Debug)]
pub struct KeySeg {
    kind: SegKind,
    pub start: usize,
    length: usize,
    null_bit: u8,
    null_pos: usize,
    /// It has a part of the column only (`HA_PART_KEY_SEG`).
    is_part: bool,
    charset: &'static CharsetInfo,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SegKind {
    /// Compared as bytes.
    Binary,
    /// `HA_KEYTYPE_TEXT`
    Text,
    /// `HA_KEYTYPE_VARTEXT1`, text or bytes: with this number of length bytes in the record.
    Var(u8),
    /// A number, whose bytes stand the other way round in a tree (`HA_SWAP_KEY`).
    Number(KeyType),
}

fn u16_at(p: &[u8]) -> usize {
    u16::from_le_bytes([p[0], p[1]]).into()
}

impl KeySeg {
    pub fn new(part: &KeyPart, field: &Field, is_tree: bool) -> KeySeg {
        let charset = if matches!(field.kind, FieldKind::Enum { .. } | FieldKind::Set { .. }) {
            my_charset_bin
        } else {
            field.charset_for_protocol()
        };
        let kind = match part.key_type {
            KeyType::Text => SegKind::Text,
            KeyType::Vartext1 | KeyType::Varbinary1 => SegKind::Var(1),
            KeyType::Vartext2 | KeyType::Varbinary2 => SegKind::Var(2),
            KeyType::Binary | KeyType::Bit | KeyType::Num => SegKind::Binary,
            number if is_tree => SegKind::Number(number),
            _ => SegKind::Binary,
        };
        KeySeg {
            kind,
            start: part.offset as usize,
            length: part.length.into(),
            null_bit: part.null_bit,
            null_pos: part.null_offset as usize,
            is_part: part.key_part_flag & HA_PART_KEY_SEG != 0,
            charset,
        }
    }

    fn is_null(&self, rec: &[u8]) -> bool {
        self.null_bit != 0 && rec[self.null_pos] & self.null_bit != 0
    }

    pub fn is_nullable(&self) -> bool {
        self.null_bit != 0
    }

    /// Bytes in a search key (`hp_make_key`): with the byte for NULL and two of length.
    pub fn store_length(&self) -> usize {
        self.length + usize::from(self.null_bit != 0) + if matches!(self.kind, SegKind::Var(_)) { 2 } else { 0 }
    }

    /// The first characters of a text, as many as the key has.
    fn cut<'a>(&self, s: &'a [u8]) -> &'a [u8] {
        if self.charset.mbmaxlen > 1 && self.is_part {
            let end = self.charset.charpos(s, self.length / self.charset.mbmaxlen as usize);
            return &s[..end.min(s.len())];
        }
        s
    }

    /// The value of a CHAR for hashing and comparing.
    fn text<'a>(&self, s: &'a [u8]) -> &'a [u8] {
        let s = self.cut(s);
        if self.charset.pad_attribute == Pad::NoPad {
            return &s[..self.charset.lengthsp(s)];
        }
        s
    }

    /// The value in a record that is not NULL.
    #[inline]
    fn value_in<'a>(&self, rec: &'a [u8]) -> &'a [u8] {
        let p = &rec[self.start..];
        match self.kind {
            SegKind::Var(1) => self.cut(&p[1..1 + p[0] as usize]),
            SegKind::Var(_) => self.cut(&p[2..2 + u16_at(p)]),
            SegKind::Text => self.text(&p[..self.length]),
            _ => &p[..self.length],
        }
    }

    /// Takes the value off a search key; `None` is NULL.
    #[inline]
    fn next_value<'a>(&self, key: &mut &'a [u8]) -> Option<&'a [u8]> {
        let mut p = &key[..self.store_length()];
        *key = &key[p.len()..];
        if self.null_bit != 0 {
            if p[0] != 0 {
                return None;
            }
            p = &p[1..];
        }
        Some(match self.kind {
            SegKind::Var(_) => self.cut(&p[2..2 + u16_at(p)]),
            SegKind::Text => self.text(p),
            _ => p,
        })
    }

    fn hash(&self, value: Option<&[u8]>, nr: &mut u64, nr2: &mut u64) {
        let Some(value) = value else {
            *nr ^= *nr << 1 | 1;
            return;
        };
        match self.kind {
            SegKind::Text | SegKind::Var(_) => self.charset.hash_sort(value, nr, nr2),
            _ => {
                for &c in value {
                    *nr ^= ((*nr & 63) + *nr2).wrapping_mul(c.into()).wrapping_add(*nr << 8);
                    *nr2 = nr2.wrapping_add(3);
                }
            }
        }
    }

    fn equal(&self, a: &[u8], b: &[u8]) -> bool {
        match self.kind {
            SegKind::Text | SegKind::Var(_) => self.charset.strnncollsp(a, b) == 0,
            _ => a == b,
        }
    }
}

/// `hp_mask`: the place in the table of hash numbers.
#[inline]
pub fn hp_mask(hash: u64, buffmax: u64, maxlength: u64) -> u32 {
    let place = hash & (buffmax - 1);
    (if place < maxlength {
        place
    } else {
        hash & ((buffmax >> 1) - 1)
    }) as u32
}

/// `hp_hashnr`: of a search key.
pub fn hp_hashnr(segs: &[KeySeg], mut key: &[u8]) -> u64 {
    let (mut nr, mut nr2) = (1, 4);
    for seg in segs {
        seg.hash(seg.next_value(&mut key), &mut nr, &mut nr2);
    }
    nr
}

/// `hp_rec_hashnr`
pub fn hp_rec_hashnr(segs: &[KeySeg], rec: &[u8]) -> u64 {
    let (mut nr, mut nr2) = (1, 4);
    for seg in segs {
        let value = (!seg.is_null(rec)).then(|| seg.value_in(rec));
        seg.hash(value, &mut nr, &mut nr2);
    }
    nr
}

/// `hp_rec_key_cmp`: whether two records have the same key.
pub fn hp_rec_key_equal(segs: &[KeySeg], a: &[u8], b: &[u8]) -> bool {
    segs.iter().all(|seg| match (seg.is_null(a), seg.is_null(b)) {
        (false, false) => seg.equal(seg.value_in(a), seg.value_in(b)),
        (a, b) => a == b,
    })
}

/// `hp_key_cmp`: whether a record has this search key.
pub fn hp_key_equal(segs: &[KeySeg], rec: &[u8], mut key: &[u8]) -> bool {
    segs.iter().all(|seg| match seg.next_value(&mut key) {
        None => seg.is_null(rec),
        Some(_) if seg.is_null(rec) => false,
        Some(value) => {
            let mut own = seg.value_in(rec);
            // Of a prefix with characters of one byte MySQL cuts the record only here, not where it makes the hash number.
            if matches!(seg.kind, SegKind::Var(_)) && !(seg.is_part && seg.charset.mbmaxlen > 1) {
                own = &own[..own.len().min(seg.length)];
            }
            seg.equal(own, value)
        }
    })
}

/// `hp_if_null_in_key`
pub fn hp_if_null_in_key(segs: &[KeySeg], rec: &[u8]) -> bool {
    segs.iter().any(|seg| seg.is_null(rec))
}

/// `store_key_length_inc`
fn store_key_length(key: &mut Vec<u8>, length: usize) {
    if length < 255 {
        key.push(length as u8);
    } else {
        key.push(255);
        key.extend((length as u16).to_be_bytes());
    }
}

/// `get_key_length`
fn next_length(key: &mut &[u8]) -> usize {
    let (length, used) = match key[0] {
        255 => (u16::from_be_bytes([key[1], key[2]]).into(), 3),
        n => (n.into(), 1),
    };
    *key = &key[used..];
    length
}

impl KeySeg {
    /// The value as a node of a tree has it.
    fn put_in_tree(&self, key: &mut Vec<u8>, value: &[u8]) {
        let cs = self.charset;
        match self.kind {
            SegKind::Number(number) => {
                let nan = match number {
                    KeyType::Float => f32::from_le_bytes([value[0], value[1], value[2], value[3]]).is_nan(),
                    KeyType::Double => f64::from_le_bytes(value.try_into().expect("eight bytes")).is_nan(),
                    _ => false,
                };
                if nan {
                    key.resize(key.len() + value.len(), 0);
                } else {
                    key.extend(value.iter().rev());
                }
            }
            SegKind::Var(_) => {
                let chars = self.length / cs.mbmaxlen as usize;
                let mut value = &value[..value.len().min(self.length)];
                if value.len() > chars {
                    value = &value[..cs.charpos(value, chars).min(value.len())];
                }
                store_key_length(key, value.len());
                key.extend(value);
            }
            _ => {
                let mut length = self.length;
                if cs.mbmaxlen > 1 {
                    length = cs.charpos(value, self.length / cs.mbmaxlen as usize).min(self.length);
                }
                key.extend(&value[..length]);
                let end = key.len() + self.length - length;
                let start = key.len();
                key.resize(end, 0);
                cs.fill(&mut key[start..], b' '.into());
            }
        }
    }
}

/// `hp_rb_make_key`: the key of a record as a tree has it. A byte 0 is NULL there, 1 is not.
pub fn hp_rb_make_key(segs: &[KeySeg], key: &mut Vec<u8>, rec: &[u8]) {
    key.clear();
    for seg in segs {
        if seg.null_bit != 0 {
            let is_null = seg.is_null(rec);
            key.push((!is_null).into());
            if is_null {
                continue;
            }
        }
        let p = &rec[seg.start..];
        let value = match seg.kind {
            SegKind::Var(1) => &p[1..1 + p[0] as usize],
            SegKind::Var(_) => &p[2..2 + u16_at(p)],
            _ => &p[..seg.length],
        };
        seg.put_in_tree(key, value);
    }
}

/// `hp_rb_pack_key`: a search key as a tree has it.
pub fn hp_rb_pack_key(segs: &[KeySeg], key: &mut Vec<u8>, mut old: &[u8], keypart_map: KeyPartMap) {
    key.clear();
    let parts = (KeyPartMap::BITS - keypart_map.leading_zeros()) as usize;
    for seg in segs.iter().take(parts) {
        let mut p = &old[..seg.store_length()];
        old = &old[p.len()..];
        if seg.null_bit != 0 {
            key.push(1 - p[0]);
            if p[0] != 0 {
                continue;
            }
            p = &p[1..];
        }
        if let SegKind::Var(_) = seg.kind {
            p = &p[2..2 + u16_at(p)];
        }
        seg.put_in_tree(key, p);
    }
}

/// What of `SEARCH_…` a comparison goes by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Search {
    /// `SEARCH_FIND | SEARCH_SAME`: the first parts, as many as the key has.
    Find,
    /// `SEARCH_FIND | SEARCH_UPDATE`: also, but a key with NULL is equal to its own record only.
    Update,
    /// `SEARCH_SAME`: the key of this very record.
    Same,
}

/// `ha_key_cmp`: a node with a key; `node_order` and `order` are the addresses of their records.
pub fn ha_key_cmp(
    segs: &[KeySeg],
    mut a: &[u8],
    mut b: &[u8],
    mut search: Search,
    node_order: impl Fn() -> u64,
    order: u64,
) -> Ordering {
    for seg in segs {
        if b.is_empty() {
            break;
        }
        if seg.null_bit != 0 {
            let (x, y) = (a[0], b[0]);
            (a, b) = (&a[1..], &b[1..]);
            if x != y {
                return x.cmp(&y);
            }
            if x == 0 {
                if search == Search::Update {
                    search = Search::Same;
                }
                continue;
            }
        }
        let (a_length, b_length) = match seg.kind {
            SegKind::Var(_) => (next_length(&mut a), next_length(&mut b)),
            _ => (seg.length, seg.length),
        };
        let (x, y) = (&a[..a_length], &b[..b_length]);
        (a, b) = (&a[a_length..], &b[b_length..]);
        let found = match seg.kind {
            SegKind::Text | SegKind::Var(_) => seg.charset.strnncollsp(x, y).cmp(&0),
            SegKind::Binary => x.cmp(y),
            SegKind::Number(number) => compare_numbers(number, x, y),
        };
        if found != Ordering::Equal {
            return found;
        }
    }
    if search == Search::Same {
        return node_order().cmp(&order);
    }
    Ordering::Equal
}

/// Numbers with the highest byte first.
fn compare_numbers(number: KeyType, x: &[u8], y: &[u8]) -> Ordering {
    match number {
        KeyType::Float => {
            let nr = |p: &[u8]| f32::from_be_bytes(p.try_into().expect("four bytes"));
            nr(x).partial_cmp(&nr(y)).unwrap_or(Ordering::Equal)
        }
        KeyType::Double => {
            let nr = |p: &[u8]| f64::from_be_bytes(p.try_into().expect("eight bytes"));
            nr(x).partial_cmp(&nr(y)).unwrap_or(Ordering::Equal)
        }
        KeyType::Int8 | KeyType::ShortInt | KeyType::Int24 | KeyType::LongInt | KeyType::Longlong => {
            // The sign first, as a negative number has the greater bytes.
            ((x[0] ^ 0x80), &x[1..]).cmp(&((y[0] ^ 0x80), &y[1..]))
        }
        _ => x.cmp(y),
    }
}

/// `heap_update_auto_increment`: the value of the AUTO_INCREMENT column in a record.
pub fn auto_increment_of(key_type: KeyType, p: &[u8]) -> u64 {
    let unsigned = |n: usize| {
        let mut bytes = [0; 8];
        bytes[..n].copy_from_slice(&p[..n]);
        u64::from_le_bytes(bytes)
    };
    let signed = |n: usize| {
        let shift = 64 - 8 * n;
        ((unsigned(n) << shift) as i64 >> shift).max(0) as u64
    };
    match key_type {
        KeyType::Int8 => signed(1),
        KeyType::Binary => unsigned(1),
        KeyType::ShortInt => signed(2),
        KeyType::UshortInt => unsigned(2),
        KeyType::Int24 => signed(3),
        KeyType::Uint24 => unsigned(3),
        KeyType::LongInt => signed(4),
        KeyType::UlongInt => unsigned(4),
        KeyType::Longlong => signed(8),
        KeyType::Ulonglong => unsigned(8),
        KeyType::Float => f32::from_le_bytes([p[0], p[1], p[2], p[3]]) as u64,
        KeyType::Double => f64::from_bits(unsigned(8)) as u64,
        _ => 0,
    }
}
