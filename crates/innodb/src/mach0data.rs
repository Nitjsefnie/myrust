// Copyright (c) 1995, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/include/mach0data.ic, storage/innobase/mach/mach0data.cc.
//! Numbers in files are big-endian. Every function takes the buffer and the offset of the number in it.

#[inline]
pub fn mach_read_from_1(b: &[u8], o: usize) -> usize {
    b[o] as usize
}

#[inline]
pub fn mach_read_from_2(b: &[u8], o: usize) -> usize {
    u16::from_be_bytes([b[o], b[o + 1]]) as usize
}

#[inline]
pub fn mach_read_from_3(b: &[u8], o: usize) -> u32 {
    u32::from_be_bytes([0, b[o], b[o + 1], b[o + 2]])
}

#[inline]
pub fn mach_read_from_4(b: &[u8], o: usize) -> u32 {
    u32::from_be_bytes(b[o..o + 4].try_into().unwrap())
}

#[inline]
pub fn mach_read_from_6(b: &[u8], o: usize) -> u64 {
    (mach_read_from_2(b, o) as u64) << 32 | mach_read_from_4(b, o + 2) as u64
}

#[inline]
pub fn mach_read_from_7(b: &[u8], o: usize) -> u64 {
    (mach_read_from_3(b, o) as u64) << 32 | mach_read_from_4(b, o + 3) as u64
}

#[inline]
pub fn mach_read_from_8(b: &[u8], o: usize) -> u64 {
    u64::from_be_bytes(b[o..o + 8].try_into().unwrap())
}

#[inline]
pub fn mach_write_to_1(b: &mut [u8], o: usize, n: usize) {
    debug_assert!(n <= 0xFF);
    b[o] = n as u8;
}

#[inline]
pub fn mach_write_to_2(b: &mut [u8], o: usize, n: usize) {
    debug_assert!(n <= 0xFFFF);
    b[o..o + 2].copy_from_slice(&(n as u16).to_be_bytes());
}

#[inline]
pub fn mach_write_to_3(b: &mut [u8], o: usize, n: u32) {
    debug_assert!(n <= 0xFF_FFFF);
    b[o..o + 3].copy_from_slice(&n.to_be_bytes()[1..]);
}

#[inline]
pub fn mach_write_to_4(b: &mut [u8], o: usize, n: u32) {
    b[o..o + 4].copy_from_slice(&n.to_be_bytes());
}

#[inline]
pub fn mach_write_to_6(b: &mut [u8], o: usize, n: u64) {
    b[o..o + 6].copy_from_slice(&n.to_be_bytes()[2..]);
}

#[inline]
pub fn mach_write_to_7(b: &mut [u8], o: usize, n: u64) {
    b[o..o + 7].copy_from_slice(&n.to_be_bytes()[1..]);
}

#[inline]
pub fn mach_write_to_8(b: &mut [u8], o: usize, n: u64) {
    b[o..o + 8].copy_from_slice(&n.to_be_bytes());
}

/// Appends `n` in 1 to 5 bytes.
pub fn mach_write_compressed(b: &mut Vec<u8>, n: u32) {
    match n {
        0..0x80 => b.push(n as u8),
        0x80..0x4000 => b.extend_from_slice(&(n as u16 | 0x8000).to_be_bytes()),
        0x4000..0x20_0000 => b.extend_from_slice(&(n | 0xC0_0000).to_be_bytes()[1..]),
        0x20_0000..0x1000_0000 => b.extend_from_slice(&(n | 0xE000_0000).to_be_bytes()),
        0xFFFF_FC00.. => b.extend_from_slice(&((n & 0x3FF) as u16 | 0xF800).to_be_bytes()),
        0xFFFE_0000.. => b.extend_from_slice(&(n & 0x1_FFFF | 0xFC_0000).to_be_bytes()[1..]),
        0xFF00_0000.. => b.extend_from_slice(&(n & 0xFF_FFFF | 0xFE00_0000).to_be_bytes()),
        _ => {
            b.push(0xF0);
            b.extend_from_slice(&n.to_be_bytes());
        }
    }
}

pub fn mach_get_compressed_size(n: u32) -> usize {
    match n {
        0..0x80 => 1,
        0x80..0x4000 | 0xFFFF_FC00.. => 2,
        0x4000..0x20_0000 | 0xFFFE_0000.. => 3,
        0x20_0000..0x1000_0000 | 0xFF00_0000.. => 4,
        _ => 5,
    }
}

pub fn mach_u64_write_compressed(b: &mut Vec<u8>, n: u64) {
    mach_write_compressed(b, (n >> 32) as u32);
    b.extend_from_slice(&(n as u32).to_be_bytes());
}

pub fn mach_u64_write_much_compressed(b: &mut Vec<u8>, n: u64) {
    if n >> 32 != 0 {
        b.push(0xFF);
        mach_write_compressed(b, (n >> 32) as u32);
    }
    mach_write_compressed(b, n as u32);
}

/// Reads a sequence of numbers, `None` where the bytes end: the form in which redo and undo records are read.
#[derive(Clone, Copy)]
pub struct Reader<'a> {
    pub buf: &'a [u8],
    pub pos: usize,
}

impl<'a> Reader<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Reader { buf, pos: 0 }
    }

    pub fn at(buf: &'a [u8], pos: usize) -> Self {
        Reader { buf, pos }
    }

    pub fn left(&self) -> usize {
        self.buf.len() - self.pos
    }

    pub fn bytes(&mut self, n: usize) -> Option<&'a [u8]> {
        let r = self.buf.get(self.pos..self.pos.checked_add(n)?)?;
        self.pos += n;
        Some(r)
    }

    pub fn u8(&mut self) -> Option<u8> {
        self.bytes(1).map(|b| b[0])
    }

    pub fn u16(&mut self) -> Option<usize> {
        self.bytes(2).map(|b| mach_read_from_2(b, 0))
    }

    pub fn u32(&mut self) -> Option<u32> {
        self.bytes(4).map(|b| mach_read_from_4(b, 0))
    }

    pub fn u64(&mut self) -> Option<u64> {
        self.bytes(8).map(|b| mach_read_from_8(b, 0))
    }

    /// `mach_parse_compressed`, `mach_read_next_compressed`
    pub fn compressed(&mut self) -> Option<u32> {
        let val = *self.buf.get(self.pos)?;
        Some(match val {
            0..0x80 => self.bytes(1)?[0] as u32,
            0x80..0xC0 => mach_read_from_2(self.bytes(2)?, 0) as u32 & 0x3FFF,
            0xC0..0xE0 => mach_read_from_3(self.bytes(3)?, 0) & 0x1F_FFFF,
            0xE0..0xF0 => mach_read_from_4(self.bytes(4)?, 0) & 0xFFF_FFFF,
            0xF0..0xF8 => mach_read_from_4(self.bytes(5)?, 1),
            0xF8..0xFC => mach_read_from_2(self.bytes(2)?, 0) as u32 & 0x3FF | 0xFFFF_FC00,
            0xFC..0xFE => mach_read_from_3(self.bytes(3)?, 0) & 0x1_FFFF | 0xFFFE_0000,
            0xFE.. => mach_read_from_3(self.bytes(4)?, 1) | 0xFF00_0000,
        })
    }

    /// `mach_u64_parse_compressed`, `mach_u64_read_next_compressed`
    pub fn u64_compressed(&mut self) -> Option<u64> {
        let high = self.compressed()? as u64;
        Some(high << 32 | self.u32()? as u64)
    }

    /// `mach_parse_u64_much_compressed`, `mach_read_next_much_compressed`
    pub fn much_compressed(&mut self) -> Option<u64> {
        if *self.buf.get(self.pos)? != 0xFF {
            return self.compressed().map(u64::from);
        }
        self.pos += 1;
        let high = self.compressed()? as u64;
        Some(high << 32 | self.compressed()? as u64)
    }
}

/// A float is stored in the byte order of the machine that InnoDB was first written on.
pub fn mach_double_read(b: &[u8]) -> f64 {
    f64::from_le_bytes(b[..8].try_into().unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compressed_numbers() {
        for n in [
            0,
            1,
            0x7F,
            0x80,
            0x3FFF,
            0x4000,
            0x1F_FFFF,
            0x20_0000,
            0xFFF_FFFF,
            0x1000_0000,
            0xFEFF_FFFF,
        ]
        .into_iter()
        .chain([
            0xFF00_0000,
            0xFFFD_FFFF,
            0xFFFE_0000,
            0xFFFF_FBFF,
            0xFFFF_FC00,
            u32::MAX,
        ]) {
            let mut b = Vec::new();
            mach_write_compressed(&mut b, n);
            assert_eq!(b.len(), mach_get_compressed_size(n), "{n:x}");
            assert_eq!(Reader::new(&b).compressed(), Some(n));
            assert_eq!(Reader::new(&b[..b.len() - 1]).compressed(), None);
            for high in [0u64, 1, 0xFFFF_FFFF] {
                let v = high << 32 | n as u64;
                let mut b = Vec::new();
                mach_u64_write_much_compressed(&mut b, v);
                mach_u64_write_compressed(&mut b, v);
                let mut r = Reader::new(&b);
                assert_eq!(
                    (r.much_compressed(), r.u64_compressed(), r.left()),
                    (Some(v), Some(v), 0)
                );
            }
        }
    }
}
