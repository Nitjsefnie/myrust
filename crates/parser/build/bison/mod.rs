//! A generator of LALR(1) parsers that reads Bison's grammar files and decides as Bison 3 does.
//!
//! It is a part of the build script, and of `examples/lalr_dump.rs`, which writes the automaton down so that
//! `tools/compare_with_bison.py` can hold it against Bison's own.

pub mod emit;
pub mod lalr;
pub mod lr0;
pub mod reader;
pub mod tables;

pub use reader::Grammar;

/// A set of small numbers, all sets of one kind having the same length.
#[derive(Clone, PartialEq, Eq)]
pub struct BitSet(Box<[u64]>);

impl BitSet {
    pub fn new(len: usize) -> Self {
        BitSet(vec![0; len.div_ceil(64)].into())
    }
    pub fn insert(&mut self, i: usize) {
        self.0[i / 64] |= 1 << (i % 64);
    }
    pub fn remove(&mut self, i: usize) {
        self.0[i / 64] &= !(1 << (i % 64));
    }
    pub fn contains(&self, i: usize) -> bool {
        self.0[i / 64] & (1 << (i % 64)) != 0
    }
    pub fn union(&mut self, other: &BitSet) {
        for (a, b) in self.0.iter_mut().zip(&other.0) {
            *a |= b;
        }
    }
    pub fn iter(&self) -> impl Iterator<Item = usize> + '_ {
        self.0.iter().enumerate().flat_map(|(w, &bits)| {
            std::iter::successors((bits != 0).then_some(bits), |b| {
                let rest = b & (b - 1);
                (rest != 0).then_some(rest)
            })
            .map(move |b| w * 64 + b.trailing_zeros() as usize)
        })
    }
}
