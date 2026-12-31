// Copyright (c) 2001, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, mysys/my_bitmap.cc.

use smallvec::SmallVec;

/// `MY_BITMAP`: a set of field numbers. Up to 128 fields need no allocation.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Bitmap {
    n_bits: u32,
    words: SmallVec<u64, 2>,
}

impl Bitmap {
    pub fn new(n_bits: u32) -> Bitmap {
        Bitmap {
            n_bits,
            words: std::iter::repeat_n(0, n_bits.div_ceil(64) as usize).collect(),
        }
    }

    pub fn full(n_bits: u32) -> Bitmap {
        let mut b = Bitmap::new(n_bits);
        b.set_all();
        b
    }

    pub fn len(&self) -> u32 {
        self.n_bits
    }

    pub fn is_empty(&self) -> bool {
        self.words.iter().all(|&w| w == 0)
    }

    #[inline]
    pub fn is_set(&self, bit: u32) -> bool {
        self.words[(bit / 64) as usize] >> (bit % 64) & 1 != 0
    }

    #[inline]
    pub fn set(&mut self, bit: u32) {
        debug_assert!(bit < self.n_bits);
        self.words[(bit / 64) as usize] |= 1 << (bit % 64);
    }

    pub fn clear(&mut self, bit: u32) {
        self.words[(bit / 64) as usize] &= !(1 << (bit % 64));
    }

    pub fn clear_all(&mut self) {
        self.words.fill(0);
    }

    pub fn set_all(&mut self) {
        self.words.fill(u64::MAX);
        if self.n_bits % 64 != 0 {
            *self.words.last_mut().expect("there are bits") = (1 << (self.n_bits % 64)) - 1;
        }
    }

    pub fn is_set_all(&self) -> bool {
        self.count() == self.n_bits
    }

    pub fn count(&self) -> u32 {
        self.words.iter().map(|w| w.count_ones()).sum()
    }

    pub fn union(&mut self, other: &Bitmap) {
        self.words.iter_mut().zip(&other.words).for_each(|(a, b)| *a |= b);
    }

    pub fn intersect(&mut self, other: &Bitmap) {
        self.words.iter_mut().zip(&other.words).for_each(|(a, b)| *a &= b);
    }

    pub fn subtract(&mut self, other: &Bitmap) {
        self.words.iter_mut().zip(&other.words).for_each(|(a, b)| *a &= !b);
    }

    pub fn is_subset(&self, of: &Bitmap) -> bool {
        self.words.iter().zip(&of.words).all(|(a, b)| a & !b == 0)
    }

    pub fn overlaps(&self, other: &Bitmap) -> bool {
        self.words.iter().zip(&other.words).any(|(a, b)| a & b != 0)
    }

    pub fn iter(&self) -> impl Iterator<Item = u32> + '_ {
        self.words.iter().enumerate().flat_map(|(i, &w)| {
            std::iter::successors((w != 0).then_some(w), |w| Some(w & (w - 1)).filter(|&w| w != 0))
                .map(move |w| i as u32 * 64 + w.trailing_zeros())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::Bitmap;

    #[test]
    fn set_operations() {
        let mut a = Bitmap::new(130);
        for bit in [0, 63, 64, 129] {
            a.set(bit);
        }
        assert_eq!(a.iter().collect::<Vec<_>>(), [0, 63, 64, 129]);
        let mut b = Bitmap::full(130);
        assert!(b.is_set_all() && a.is_subset(&b) && a.overlaps(&b));
        b.subtract(&a);
        assert!(!a.overlaps(&b) && b.count() == 126);
        b.union(&a);
        assert!(b.is_set_all());
    }
}
