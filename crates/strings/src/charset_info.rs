// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, include/mysql/strings/m_ctype.h and strings/collations.cc.

//! `CharsetInfo`: a collation with its character set, and how to find one.

use crate::charset_list::{ALL, BY_NAME};
pub use crate::charset_list::{CharsetHandler, CollationHandler};
use crate::ctype_cjk::MbTables;
use crate::tables::{CollParam, UcaInfo, UniIdx, UnicaseInfo, Words256};

// What `mb_wc` and `wc_mb` return without a character.
/// No character begins with these bytes.
pub const MY_CS_ILSEQ: i32 = 0;
/// The character set does not have the character.
pub const MY_CS_ILUNI: i32 = 0;
/// There are no bytes, or there is no room. The next ones: the character has as many bytes, and not all are there.
pub const MY_CS_TOOSMALL: i32 = -101;
pub const MY_CS_TOOSMALL2: i32 = -102;
pub const MY_CS_TOOSMALL3: i32 = -103;
pub const MY_CS_TOOSMALL4: i32 = -104;
pub const MY_CS_TOOSMALL5: i32 = -105;

pub const MY_REPERTOIRE_ASCII: u32 = 1;
pub const MY_REPERTOIRE_EXTENDED: u32 = 2;
pub const MY_REPERTOIRE_UNICODE30: u32 = 3;

/// For `strnxfrm`: fill up all of the room.
pub const MY_STRXFRM_PAD_TO_MAXLEN: u32 = 0x80;

/// What `scan` looks for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Sequence {
    /// `MY_SEQ_INTTAIL`: a point and zeros behind it.
    Inttail,
    /// `MY_SEQ_SPACES`
    Spaces,
}

// Bits of `CharsetInfo::state`.
pub const MY_CS_COMPILED: u32 = 1 << 0;
pub const MY_CS_LOADED: u32 = 1 << 3;
/// The order is that of the bytes.
pub const MY_CS_BINSORT: u32 = 1 << 4;
/// The default collation of its character set.
pub const MY_CS_PRIMARY: u32 = 1 << 5;
/// The weights are not simply `sort_order`.
pub const MY_CS_STRNXFRM: u32 = 1 << 6;
pub const MY_CS_UNICODE: u32 = 1 << 7;
pub const MY_CS_READY: u32 = 1 << 8;
pub const MY_CS_AVAILABLE: u32 = 1 << 9;
/// Case sensitive.
pub const MY_CS_CSSORT: u32 = 1 << 10;
/// Not shown by SHOW.
pub const MY_CS_HIDDEN: u32 = 1 << 11;
pub const MY_CS_PUREASCII: u32 = 1 << 12;
/// ASCII text is not the same bytes in this character set.
pub const MY_CS_NONASCII: u32 = 1 << 13;
/// Has characters beyond U+FFFF.
pub const MY_CS_UNICODE_SUPPLEMENT: u32 = 1 << 14;
pub const MY_CS_LOWER_SORT: u32 = 1 << 15;
pub const MY_CS_INLINE: u32 = 1 << 16;

// Bits of `CharsetInfo::ctype`.
pub const MY_CHAR_U: u8 = 0o1;
pub const MY_CHAR_L: u8 = 0o2;
pub const MY_CHAR_NMR: u8 = 0o4;
pub const MY_CHAR_SPC: u8 = 0o10;
pub const MY_CHAR_PNT: u8 = 0o20;
pub const MY_CHAR_CTR: u8 = 0o40;
pub const MY_CHAR_B: u8 = 0o100;
pub const MY_CHAR_X: u8 = 0o200;

/// Whether strings are compared as if spaces followed them without end.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Pad {
    PadSpace,
    NoPad,
}

/// `CHARSET_INFO`. Every one is static: a collation is passed as `&'static CharsetInfo`.
pub struct CharsetInfo {
    /// The id of the collation, as on disk and in the protocol.
    pub number: u32,
    /// The id of the default collation of the character set.
    pub primary_number: u32,
    /// The id of the binary collation of the character set; 0 if it has none.
    pub binary_number: u32,
    /// `MY_CS_` bits.
    pub state: u32,
    pub csname: &'static str,
    pub m_coll_name: &'static str,
    pub comment: &'static str,
    /// Shown as `Sortlen`.
    pub strxfrm_multiply: u32,
    pub caseup_multiply: u8,
    pub casedn_multiply: u8,
    pub mbminlen: u32,
    pub mbmaxlen: u32,
    pub min_sort_char: u32,
    pub max_sort_char: u32,
    pub pad_char: u8,
    pub escape_with_backslash_is_dangerous: bool,
    pub levels_for_compare: u8,
    pub pad_attribute: Pad,
    pub cset: CharsetHandler,
    pub coll: CollationHandler,
    /// The class of each byte (`MY_CHAR_` bits).
    pub ctype: Option<&'static [u8; 256]>,
    pub to_lower: Option<&'static [u8; 256]>,
    pub to_upper: Option<&'static [u8; 256]>,
    pub sort_order: Option<&'static [u8; 256]>,
    pub(crate) tab_to_uni: Option<Words256>,
    pub(crate) tab_from_uni: Option<&'static [UniIdx]>,
    pub(crate) caseinfo: Option<&'static UnicaseInfo>,
    pub(crate) uca: Option<&'static UcaInfo>,
    pub(crate) coll_param: Option<&'static CollParam>,
    pub(crate) mb: Option<&'static MbTables>,
}

impl CharsetInfo {
    pub fn is_primary(&self) -> bool {
        self.state & MY_CS_PRIMARY != 0
    }

    /// The binary collation of a character set, or `binary`.
    pub fn is_binsort(&self) -> bool {
        self.state & MY_CS_BINSORT != 0
    }

    /// `use_strnxfrm`: the weights are not simply those of `sort_order`.
    pub fn use_strnxfrm(&self) -> bool {
        self.state & MY_CS_STRNXFRM != 0
    }

    /// The class of a byte, as the other functions of this kind for character sets that contain ASCII.
    #[inline(always)]
    pub fn ctype(&self, c: u8) -> u8 {
        self.ctype.map_or(0, |ctype| ctype[c as usize])
    }

    pub fn isspace(&self, c: u8) -> bool {
        self.ctype(c) & MY_CHAR_SPC != 0
    }

    pub fn isdigit(&self, c: u8) -> bool {
        self.ctype(c) & MY_CHAR_NMR != 0
    }

    pub fn isxdigit(&self, c: u8) -> bool {
        self.ctype(c) & MY_CHAR_X != 0
    }

    pub fn isalpha(&self, c: u8) -> bool {
        self.ctype(c) & (MY_CHAR_U | MY_CHAR_L) != 0
    }

    pub fn isupper(&self, c: u8) -> bool {
        self.ctype(c) & MY_CHAR_U != 0
    }

    pub fn islower(&self, c: u8) -> bool {
        self.ctype(c) & MY_CHAR_L != 0
    }

    pub fn isalnum(&self, c: u8) -> bool {
        self.ctype(c) & (MY_CHAR_U | MY_CHAR_L | MY_CHAR_NMR) != 0
    }

    pub fn ispunct(&self, c: u8) -> bool {
        self.ctype(c) & MY_CHAR_PNT != 0
    }

    pub fn isgraph(&self, c: u8) -> bool {
        self.ctype(c) & (MY_CHAR_PNT | MY_CHAR_U | MY_CHAR_L | MY_CHAR_NMR) != 0
    }

    pub fn iscntrl(&self, c: u8) -> bool {
        self.ctype(c) & MY_CHAR_CTR != 0
    }

    pub fn isvar(&self, c: u8) -> bool {
        self.isalnum(c) || c == b'_'
    }

    // Tables that the kind of the collation implies.

    #[inline(always)]
    pub(crate) fn sort_order(&self) -> &'static [u8; 256] {
        self.sort_order.expect("a collation with weights of bytes")
    }

    #[inline(always)]
    pub(crate) fn caseinfo(&self) -> &'static UnicaseInfo {
        self.caseinfo.expect("a collation with a table of letters")
    }

    #[inline(always)]
    pub(crate) fn uca(&self) -> &'static UcaInfo {
        self.uca.expect("a collation of UCA")
    }

    #[inline(always)]
    pub(crate) fn mb(&self) -> &'static MbTables {
        self.mb.expect("a character set with tables of characters")
    }

    /// `my_charset_is_ascii_based`
    pub fn is_ascii_based(&self) -> bool {
        self.state & MY_CS_NONASCII == 0
    }
}

impl PartialEq for CharsetInfo {
    fn eq(&self, other: &CharsetInfo) -> bool {
        self.number == other.number
    }
}

impl Eq for CharsetInfo {}

impl std::fmt::Debug for CharsetInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.m_coll_name)
    }
}

/// The same character set, whatever the collation.
pub fn my_charset_same(cs1: &CharsetInfo, cs2: &CharsetInfo) -> bool {
    cs1.csname == cs2.csname
}

/// All collations, in the order of their ids.
pub fn all_charsets() -> &'static [CharsetInfo] {
    &ALL
}

/// `get_charset(id)`
pub fn find_by_id(id: u32) -> Option<&'static CharsetInfo> {
    ALL.binary_search_by_key(&id, |cs| cs.number).ok().map(|i| &ALL[i])
}

/// `get_charset_by_name(name)`: finds a collation, whatever the case of the letters.
pub fn find_by_name(name: &[u8]) -> Option<&'static CharsetInfo> {
    BY_NAME
        .binary_search_by(|&i| {
            let known = ALL[i as usize].m_coll_name.bytes();
            known.cmp(name.iter().map(u8::to_ascii_lowercase))
        })
        .ok()
        .map(|i| &ALL[BY_NAME[i] as usize])
}

/// `get_charset_by_csname(name, MY_CS_PRIMARY)`: the default collation of a character set.
pub fn find_primary(csname: &[u8]) -> Option<&'static CharsetInfo> {
    ALL.iter()
        .find(|cs| cs.is_primary() && cs.csname.as_bytes().eq_ignore_ascii_case(csname))
}

/// `get_charset_by_csname(name, MY_CS_BINSORT)`: the binary collation of a character set.
pub fn find_default_binary(csname: &[u8]) -> Option<&'static CharsetInfo> {
    find_by_id(find_primary(csname)?.binary_number)
}
