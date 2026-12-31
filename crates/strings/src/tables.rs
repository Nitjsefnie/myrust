// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, include/mysql/strings/m_ctype.h and strings/str_uca_type.h.

//! How the tables made by `tools/charset_tables.py` are read. They stay as they are in the program's file: nothing is
//! decoded or built at the start, and a page that no one asks for is never loaded.

use crate::charset_list::{CASE_PAGES, UCA900_PAIRS};

/// Table `i` of 256 bytes.
pub(crate) const fn bytes256(i: usize) -> &'static [u8; 256] {
    static BYTES: &[u8] = include_bytes!("charset_bytes.bin");
    match BYTES.split_at(i * 256).1.first_chunk() {
        Some(table) => table,
        None => panic!("no such table"),
    }
}

/// 256 numbers of 16 bits.
#[derive(Clone, Copy)]
pub struct Words256(&'static [u8; 512]);

/// Table `i` of 256 numbers of 16 bits.
pub(crate) const fn words256(i: usize) -> Words256 {
    static WORDS: &[u8] = include_bytes!("charset_words.bin");
    match WORDS.split_at(i * 512).1.first_chunk() {
        Some(table) => Words256(table),
        None => panic!("no such table"),
    }
}

impl Words256 {
    #[inline(always)]
    pub(crate) fn get(self, i: u8) -> u16 {
        let i = i as usize * 2;
        u16::from_le_bytes([self.0[i], self.0[i + 1]])
    }
}

/// `MY_UNI_IDX`: characters of an 8-bit character set for a range of Unicode.
pub struct UniIdx {
    pub(crate) from: u16,
    pub(crate) to: u16,
    /// Where they begin in the table.
    pub(crate) tab: u16,
}

pub(crate) static FROM_UNI: &[u8] = include_bytes!("from_uni.bin");

/// `MY_UNICASE_INFO`: upper and lower case of the letters of a character set.
pub struct UnicaseInfo {
    pub(crate) maxchar: u32,
    /// For each 256 characters the number of a page, from 1; 0 where no character has a case. Pages at the end are left out.
    pub(crate) page: &'static [u8],
}

/// A page of `UnicaseInfo`: how far the upper, lower and sorted form are from each character.
#[derive(Clone, Copy)]
pub(crate) struct CasePage(&'static [u16; 3]);

impl UnicaseInfo {
    #[inline(always)]
    pub(crate) fn page(&self, i: u32) -> Option<CasePage> {
        match self.page.get(i as usize) {
            None | Some(0) => None,
            Some(&n) => Some(CasePage(&CASE_PAGES[n as usize - 1])),
        }
    }
}

impl CasePage {
    /// A letter keeps the bits above the lowest 16.
    #[inline(always)]
    fn change(self, column: usize, wc: u32) -> u32 {
        let distance = words256(self.0[column] as usize).get(wc as u8);
        (wc & !0xFFFF) | (wc as u16).wrapping_add(distance) as u32
    }

    #[inline(always)]
    pub(crate) fn toupper(self, wc: u32) -> u32 {
        self.change(0, wc)
    }

    #[inline(always)]
    pub(crate) fn tolower(self, wc: u32) -> u32 {
        self.change(1, wc)
    }

    #[inline(always)]
    pub(crate) fn sort(self, wc: u32) -> u32 {
        self.change(2, wc)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum UcaVersion {
    V400,
    V520,
    V900,
}

/// `MY_UCA_INFO`: weights by the Unicode Collation Algorithm, with the rules of a language worked in.
pub struct UcaInfo {
    pub(crate) version: UcaVersion,
    pub(crate) maxchar: u32,
    /// Whether the weights are not those of the standard.
    pub(crate) tailored: bool,
    /// For each 65536 characters a table of the numbers of their pages.
    pub(crate) planes: &'static [u16],
    pub(crate) contractions: Option<Contractions>,
}

/// `MY_UCA_INFO::contraction_nodes` and `contraction_flags`.
pub(crate) struct Contractions {
    /// How many of `nodes` begin a contraction; they are the first.
    pub(crate) roots: u16,
    /// Tables of `MY_UCA_CNT_` bits by the low 12 bits of a character.
    pub(crate) flags: [u16; 16],
    pub(crate) nodes: &'static [ContractionNode],
}

/// `MY_CONTRACTION`
pub(crate) struct ContractionNode {
    pub(crate) ch: u32,
    /// Where the weights begin in the pool of the version.
    pub(crate) weight: u16,
    /// How many collation elements (weights before 9.0.0) there are.
    pub(crate) count: u8,
    /// 0 if no contraction ends here.
    pub(crate) contraction_len: u8,
    /// Place and number in `Contractions::nodes`.
    pub(crate) child_nodes: (u16, u16),
    pub(crate) child_nodes_context: (u16, u16),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Language {
    /// `ja_coll_param`
    Japanese,
    /// `zh_coll_param`
    Chinese,
    Other,
}

/// `Coll_param`
pub struct CollParam {
    pub(crate) language: Language,
    pub(crate) case_first_upper: bool,
    /// Primary weights to move: first, last, new first.
    pub(crate) reorder: &'static [(u16, u16, u16)],
}

/// A collation element of UCA 9.0.0: 16 bits of primary weight, 12 bits for the pair of the others, and a 1.
#[derive(Clone, Copy)]
pub(crate) struct Ce(pub(crate) u32);

impl Ce {
    #[inline(always)]
    pub(crate) fn primary(self) -> u16 {
        (self.0 >> 16) as u16
    }

    #[inline(always)]
    pub(crate) fn weight(self, level: u32) -> u16 {
        let pair = UCA900_PAIRS[(self.0 >> 4) as usize & 511];
        match level {
            0 => self.primary(),
            1 => pair.0,
            _ => pair.1,
        }
    }
}

/// The weights of a character in UCA 9.0.0.
#[derive(Clone, Copy)]
pub(crate) enum Entry900 {
    /// Not in the table: computed.
    Implicit,
    One(Ce),
    /// Place and number of elements in the pool.
    Many(u32, u32),
}

/// 256 entries of characters.
#[derive(Clone, Copy)]
pub(crate) struct Page900(&'static [u8; 1024]);

impl Page900 {
    #[inline(always)]
    fn raw(self, i: u8) -> u32 {
        let i = i as usize * 4;
        u32::from_le_bytes([self.0[i], self.0[i + 1], self.0[i + 2], self.0[i + 3]])
    }

    /// The single element of a character that has one, as all of ASCII but the control characters.
    #[inline(always)]
    pub(crate) fn single(self, i: u8) -> Ce {
        Ce(self.raw(i))
    }

    #[inline(always)]
    pub(crate) fn get(self, i: u8) -> Entry900 {
        let entry = self.raw(i);
        match entry & 15 {
            1 => Entry900::One(Ce(entry)),
            0 => Entry900::Implicit,
            count => Entry900::Many(entry >> 4, count),
        }
    }
}

#[inline(always)]
fn page900(number: u16) -> Page900 {
    static PAGES: &[u8] = include_bytes!("uca900_pages.bin");
    let page = PAGES.split_at((number as usize - 1) * 1024).1.first_chunk();
    Page900(page.expect("the number of a page"))
}

/// Element `i` of the pool of UCA 9.0.0.
#[inline(always)]
pub(crate) fn pool900(i: u32) -> Ce {
    static POOL: &[u8] = include_bytes!("uca900_pool.bin");
    let i = i as usize * 4;
    Ce(u32::from_le_bytes([POOL[i], POOL[i + 1], POOL[i + 2], POOL[i + 3]]))
}

/// Number `i` of the pool of the older versions: sequences of a length, that many weights, and 0.
#[inline(always)]
pub(crate) fn pool(i: u32) -> u16 {
    static POOL: &[u8] = include_bytes!("uca_pool.bin");
    let i = i as usize * 2;
    u16::from_le_bytes([POOL[i], POOL[i + 1]])
}

impl UcaInfo {
    #[inline(always)]
    fn page_number(&self, wc: u32) -> u16 {
        words256(self.planes[(wc >> 16) as usize] as usize).get((wc >> 8) as u8)
    }

    /// The page of a character, if it has one. `wc` is at most `maxchar`.
    #[inline(always)]
    pub(crate) fn page900(&self, wc: u32) -> Option<Page900> {
        match self.page_number(wc) {
            0 => None,
            number => Some(page900(number)),
        }
    }

    /// The same for the older versions. An entry is a weight, or 0x8000 and the place of a sequence in the pool, or
    /// `ENTRY_IMPLICIT`.
    #[inline(always)]
    pub(crate) fn page(&self, wc: u32) -> Option<Words256> {
        match self.page_number(wc) {
            0 => None,
            number => Some(words256(number as usize)),
        }
    }
}

/// The weights are computed, though the page is there.
pub(crate) const ENTRY_IMPLICIT: u16 = 0x8000;

/// `MY_UCA_CNT_HEAD`: may begin a contraction.
pub(crate) const MY_UCA_CNT_HEAD: u8 = 1;
/// May end a contraction.
pub(crate) const MY_UCA_CNT_TAIL: u8 = 2;
/// May be the first of two characters of which the second gets other weights behind it.
pub(crate) const MY_UCA_PREVIOUS_CONTEXT_HEAD: u8 = 64;
pub(crate) const MY_UCA_PREVIOUS_CONTEXT_TAIL: u8 = 128;

impl Contractions {
    /// The bits of a character. Others with the same low 12 bits have the same.
    #[inline(always)]
    pub(crate) fn flags(&self, wc: u32) -> u8 {
        bytes256(self.flags[(wc >> 8) as usize & 15] as usize)[wc as usize & 255]
    }

    fn find(&self, (first, count): (u16, u16), ch: u32) -> Option<&'static ContractionNode> {
        let nodes = &self.nodes[first as usize..][..count as usize];
        nodes.binary_search_by_key(&ch, |n| n.ch).ok().map(|i| &nodes[i])
    }

    /// The node of a character that begins a contraction.
    pub(crate) fn root(&self, ch: u32) -> Option<&'static ContractionNode> {
        self.find((0, self.roots), ch)
    }

    pub(crate) fn child(&self, node: &ContractionNode, ch: u32) -> Option<&'static ContractionNode> {
        self.find(node.child_nodes, ch)
    }

    pub(crate) fn child_context(&self, node: &ContractionNode, ch: u32) -> Option<&'static ContractionNode> {
        self.find(node.child_nodes_context, ch)
    }

    /// `my_uca_contraction2_weight`: whether two characters are a contraction, and its first weight.
    pub(crate) fn contraction2(&self, version: UcaVersion, wc1: u32, wc2: u32) -> Option<u16> {
        let node = self.child(self.root(wc1)?, wc2)?;
        if node.contraction_len == 0 {
            return None;
        }
        Some(match version {
            UcaVersion::V900 => pool900(node.weight as u32).primary(),
            _ => pool(node.weight as u32),
        })
    }
}
