// Copyright (c) 2004, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, strings/ctype-uca.cc.

//! The Unicode Collation Algorithm. The rules of the languages are not read here: their result is in the tables.

use crate::charset_info::*;
use crate::ctype_mb::MbWc;
use crate::ctype_simple::hash_add;
use crate::ctype_utf8::put_weight;
use crate::tables::*;

const JA_KATA_QUAT_WEIGHT: i32 = 0x08;
const JA_HIRA_QUAT_WEIGHT: i32 = 0x02;
const CASE_FIRST_UPPER_MASK: u16 = 0x0100;
const CASE_FIRST_LOWER_MASK: u16 = 0x0300;

/// `my_uca_scanner`: goes over a string and gives its weights, level after level. -1 is the end, 0 the border of two levels.
pub(crate) trait Scanner {
    fn next(&mut self) -> i32;
    fn weight_level(&self) -> u32;
}

/// The longest contraction at the start of a string: its node, and how many bytes behind the first character it takes.
fn contraction_find<M: MbWc>(
    m: M,
    contractions: &Contractions,
    wc: u32,
    behind: &[u8],
) -> Option<(&'static ContractionNode, usize)> {
    let mut node = contractions.root(wc)?;
    let (mut longest, mut pos) = (None, 0);
    loop {
        if node.contraction_len != 0 {
            longest = Some((node, pos));
        }
        let (len, wc) = m.mb_wc(&behind[pos..]);
        if len <= 0 {
            return longest;
        }
        pos += len as usize;
        match contractions.child(node, wc) {
            None => return longest,
            Some(child) => node = child,
        }
    }
}

/// Weights for a character that depend on the one before.
fn previous_context_find(contractions: &Contractions, wc0: u32, wc1: u32) -> Option<&'static ContractionNode> {
    contractions.child_context(contractions.root(wc1)?, wc0)
}

/// `uca_scanner_any`: weights before UCA 9.0.0, which have one level.
pub(crate) struct ScannerAny<'a, M> {
    m: M,
    uca: &'static UcaInfo,
    s: &'a [u8],
    weight_lv: u32,
    /// The next weight of the last character in the pool; it has none left if there is a 0.
    wbeg: u32,
    /// The second of two computed weights, if it is still to come.
    implicit: u16,
    /// No character has been read whose weights are known.
    nochar: bool,
    prev_char: u32,
    /// How many characters have been read.
    char_index: u32,
}

impl<'a, M: MbWc> ScannerAny<'a, M> {
    fn new(m: M, cs: &CharsetInfo, s: &'a [u8]) -> Self {
        ScannerAny {
            m,
            uca: cs.uca(),
            s,
            weight_lv: 0,
            wbeg: 0,
            implicit: 0,
            nochar: true,
            prev_char: 0,
            char_index: 0,
        }
    }

    fn next_implicit(&mut self, ch: u32) -> i32 {
        let (lead, trail) = implicit_any(ch);
        self.implicit = trail;
        lead as i32
    }
}

fn implicit_any(ch: u32) -> (u16, u16) {
    let base = match ch {
        0x3400..=0x4DB5 => 0xFB80,
        0x4E00..=0x9FA5 => 0xFB40,
        _ => 0xFBC0,
    };
    ((base + (ch >> 15)) as u16, (ch & 0x7FFF | 0x8000) as u16)
}

impl<M: MbWc> Scanner for ScannerAny<'_, M> {
    #[inline(always)]
    fn weight_level(&self) -> u32 {
        self.weight_lv
    }

    #[inline(always)]
    fn next(&mut self) -> i32 {
        if self.wbeg != 0 {
            let weight = pool(self.wbeg);
            if weight != 0 {
                self.wbeg += 1;
                return weight as i32;
            }
            self.wbeg = 0;
        }
        if self.implicit != 0 {
            return std::mem::take(&mut self.implicit) as i32;
        }
        loop {
            let (mblen, wc) = self.m.mb_wc(self.s);
            if mblen <= 0 {
                self.weight_lv += 1;
                return -1;
            }
            self.s = &self.s[mblen as usize..];
            self.char_index += 1;
            if wc > self.uca.maxchar {
                self.nochar = true;
                return 0xFFFD;
            }
            if let Some(contractions) = &self.uca.contractions {
                let flags = contractions.flags(wc);
                if flags & MY_UCA_PREVIOUS_CONTEXT_TAIL != 0
                    && !self.nochar
                    && contractions.flags(self.prev_char) & MY_UCA_PREVIOUS_CONTEXT_HEAD != 0
                    && let Some(node) = previous_context_find(contractions, self.prev_char, wc)
                {
                    self.prev_char = 0;
                    self.wbeg = node.weight as u32 + 1;
                    return pool(node.weight as u32) as i32;
                }
                if flags & MY_UCA_CNT_HEAD != 0
                    && let Some((node, len)) = contraction_find(self.m, contractions, wc, self.s)
                {
                    self.s = &self.s[len..];
                    self.char_index += node.contraction_len as u32 - 1;
                    self.wbeg = node.weight as u32 + 1;
                    self.nochar = false;
                    return pool(node.weight as u32) as i32;
                }
                self.prev_char = wc;
            }
            self.nochar = false;
            let Some(page) = self.uca.page(wc) else {
                return self.next_implicit(wc);
            };
            match page.get(wc as u8) {
                0 => {}
                ENTRY_IMPLICIT => return self.next_implicit(wc),
                place if place > 0x8000 => {
                    let place = (place & 0x7FFF) as u32 + 1;
                    let weight = pool(place);
                    if weight != 0 {
                        self.wbeg = place + 1;
                        return weight as i32;
                    }
                }
                weight => return weight as i32,
            }
        }
    }
}

/// `uca_scanner_900`
pub(crate) struct Scanner900<'a, M, const LEVELS_FOR_COMPARE: u32> {
    m: M,
    uca: &'static UcaInfo,
    param: Option<&'static CollParam>,
    s: &'a [u8],
    /// The whole string, to begin again at the next level.
    sbeg_dup: &'a [u8],
    weight_lv: u32,
    /// The next collation element of the last character: a place in the pool, or in `implicit` if `is_implicit`.
    wbeg: u32,
    num_of_ce_left: u32,
    is_implicit: bool,
    implicit: [(u16, u16, u16); 3],
    prev_char: u32,
    /// In Japanese a weight behind 0xFB86, which moves it behind the Chinese characters.
    moved_weight: u16,
    /// Japanese: whether there are kana, which alone have a weight at the fourth level.
    has_quaternary_weight: bool,
}

/// The weights of a character that is not in the table. Those of Hangul syllables are of the letters they are made of.
fn implicit_900(uca: &UcaInfo, param: Option<&CollParam>, ch: u32) -> ([(u16, u16, u16); 3], u32) {
    let mut weights = [(0, 0, 0); 3];
    if (0xAC00..=0xD7AF).contains(&ch) {
        let index = ch - 0xAC00;
        let trail = index % 28;
        let jamo = [0x1100 + index / 588, 0x1161 + index % 588 / 28, 0x11A7 + trail];
        let count = if trail == 0 { 2 } else { 3 };
        for (weights, &jamo) in weights.iter_mut().zip(&jamo[..count]) {
            if let Some(page) = uca.page900(jamo) {
                let ce = page.single(jamo as u8);
                *weights = (ce.primary(), ce.weight(1), ce.weight(2));
            }
        }
        return (weights, count as u32);
    }
    let chinese = param.is_some_and(|param| param.language == Language::Chinese);
    let mut trail = (ch & 0x7FFF | 0x8000) as u16;
    let mut lead = (ch >> 15) as u16
        + match ch {
            0x17000..=0x18AFF => {
                trail = ((ch - 0x17000) | 0x8000) as u16;
                0xFB00 - (ch >> 15) as u16
            }
            0x3400..=0x4DB5 | 0x20000..=0x2A6D6 | 0x2A700..=0x2B734 | 0x2B740..=0x2B81D | 0x2B820..=0x2CEA1 => 0xFB80,
            0x4E00..=0x9FD5 | 0xFA0E..=0xFA29 => 0xFB40,
            _ => 0xFBC0,
        };
    if chinese {
        // Exchanged here because all weights of this collation are exchanged once more on their way out.
        (lead, trail) = (zh_swap(change_zh_implicit(lead)), zh_swap(trail));
    }
    weights[0] = (lead, 0x20, 2);
    weights[1] = (trail, 0, 0);
    (weights, 2)
}

/// Computed weights in the Chinese collation: the Chinese characters without a place in its order come behind those with
/// one and before all other letters.
fn change_zh_implicit(weight: u16) -> u16 {
    match weight {
        0xFB00 => 0xF621,
        0xFB40 => 0xBDBF,
        0xFB41 => 0xBDC0,
        0xFB80 => 0xBDC1,
        0xFB84 => 0xBDC2,
        0xFB85 => 0xBDC3,
        _ => weight - 0xFBC0 + 0xF622,
    }
}

/// Exchanges two ranges of primary weights. The tables of the Chinese collation are written so that most of its pages are
/// those of the standard: the letters behind the Chinese characters have moved from 0x1C47 to 0xBDC4.
#[inline(always)]
fn zh_swap(weight: u16) -> u16 {
    match weight {
        0x1C47..=0x54A3 => weight + (0xBDC4 - 0x1C47),
        0xBDC4..=0xF620 => weight - (0xBDC4 - 0x1C47),
        _ => weight,
    }
}

fn is_hiragana(wc: u32) -> bool {
    matches!(wc, 0x3041..=0x3096 | 0x309D | 0x309E)
}

fn is_katakana(wc: u32) -> bool {
    matches!(wc, 0x30A1..=0x30FA | 0xFF66..=0xFF9D | 0x30FC..=0x30FE)
}

impl<'a, M: MbWc, const LEVELS_FOR_COMPARE: u32> Scanner900<'a, M, LEVELS_FOR_COMPARE> {
    #[inline(always)]
    fn new(m: M, cs: &CharsetInfo, s: &'a [u8]) -> Self {
        Scanner900 {
            m,
            uca: cs.uca(),
            param: cs.coll_param,
            s,
            sbeg_dup: s,
            weight_lv: 0,
            wbeg: 0,
            num_of_ce_left: 0,
            is_implicit: false,
            implicit: [(0, 0, 0); 3],
            prev_char: 0,
            moved_weight: 0,
            has_quaternary_weight: false,
        }
    }

    #[inline(always)]
    fn is_japanese(&self) -> bool {
        self.param.is_some_and(|param| param.language == Language::Japanese)
    }

    #[inline(always)]
    fn weight_at(&self, i: u32) -> u16 {
        if self.is_implicit {
            let (primary, secondary, tertiary) = self.implicit[i as usize];
            return match self.weight_lv {
                0 => primary,
                1 => secondary,
                _ => tertiary,
            };
        }
        pool900(i).weight(self.weight_lv)
    }

    /// The next weight of the last character that is not 0, or -1.
    #[inline(always)]
    fn more_weight(&mut self) -> i32 {
        while self.num_of_ce_left != 0 {
            let weight = self.weight_at(self.wbeg);
            self.wbeg += 1;
            self.num_of_ce_left -= 1;
            if weight != 0 {
                return weight as i32;
            }
        }
        -1
    }

    fn next_implicit(&mut self, ch: u32) -> i32 {
        let count;
        (self.implicit, count) = implicit_900(self.uca, self.param, ch);
        self.is_implicit = true;
        self.wbeg = 1;
        self.num_of_ce_left = count - 1;
        self.weight_at(0) as i32
    }

    fn start(&mut self, place: u32, count: u32) -> i32 {
        self.is_implicit = false;
        self.wbeg = place + 1;
        self.num_of_ce_left = count - 1;
        pool900(place).weight(self.weight_lv) as i32
    }

    #[inline(always)]
    fn next_raw(&mut self) -> i32 {
        let remain_weight = self.more_weight();
        if remain_weight >= 0 {
            return remain_weight;
        }
        loop {
            let (mblen, wc) = self.m.mb_wc(self.s);
            if mblen <= 0 {
                self.weight_lv += 1;
                if self.weight_lv >= LEVELS_FOR_COMPARE
                    || (LEVELS_FOR_COMPARE == 4
                        && self.weight_lv == 3
                        && !self.has_quaternary_weight
                        && self.is_japanese())
                {
                    return -1;
                }
                self.s = self.sbeg_dup;
                return 0;
            }
            self.s = &self.s[mblen as usize..];
            if let Some(contractions) = &self.uca.contractions {
                let flags = contractions.flags(wc);
                if flags & MY_UCA_PREVIOUS_CONTEXT_TAIL != 0
                    && contractions.flags(self.prev_char) & MY_UCA_PREVIOUS_CONTEXT_HEAD != 0
                    && let Some(node) = previous_context_find(contractions, self.prev_char, wc)
                {
                    let prev_char = std::mem::take(&mut self.prev_char);
                    if LEVELS_FOR_COMPARE == 4 && self.weight_lv == 3 && self.is_japanese() {
                        // An iteration or length mark has the weight of the kana before it.
                        self.num_of_ce_left = 0;
                        return if is_hiragana(prev_char) {
                            JA_HIRA_QUAT_WEIGHT
                        } else {
                            JA_KATA_QUAT_WEIGHT
                        };
                    }
                    return self.start(node.weight as u32, node.count as u32);
                }
                if flags & MY_UCA_CNT_HEAD != 0
                    && let Some((node, len)) = contraction_find(self.m, contractions, wc, self.s)
                {
                    self.s = &self.s[len..];
                    return self.start(node.weight as u32, node.count as u32);
                }
                self.prev_char = wc;
            }
            if LEVELS_FOR_COMPARE == 4 && self.is_japanese() {
                if self.weight_lv == 0 {
                    self.has_quaternary_weight |= is_katakana(wc) || is_hiragana(wc);
                } else if self.weight_lv == 3 {
                    if is_katakana(wc) {
                        return JA_KATA_QUAT_WEIGHT;
                    }
                    if is_hiragana(wc) {
                        return JA_HIRA_QUAT_WEIGHT;
                    }
                    continue;
                }
            }
            let Some(page) = self.uca.page900(wc) else {
                return self.next_implicit(wc);
            };
            let weight = match page.get(wc as u8) {
                Entry900::One(ce) => ce.weight(self.weight_lv) as i32,
                Entry900::Many(place, count) => self.start(place, count),
                Entry900::Implicit => self.next_implicit(wc),
            };
            if weight != 0 {
                return weight;
            }
            // A character whose first element has no weight at this level is passed over with all its elements.
            self.num_of_ce_left = 0;
        }
    }

    /// Moves a primary weight where the language has another order of the groups of characters.
    fn apply_reorder_param(&mut self, param: &CollParam, weight: u16) -> u16 {
        if param.language == Language::Chinese {
            return zh_swap(weight);
        }
        for &(old_begin, old_end, new_begin) in param.reorder {
            if (old_begin..=old_end).contains(&weight) {
                if param.language == Language::Japanese && new_begin == 0 {
                    // Behind all Chinese characters: [FB86 0000 0000] comes before each such weight.
                    self.moved_weight = weight;
                    return 0xFB86;
                }
                return weight - old_begin + new_begin;
            }
        }
        weight
    }

    /// For each weight calls `func`, which says whether to go on. If `preaccept_data(n)` is true, it will do so for the next n.
    #[inline(always)]
    fn for_each_weight(
        &mut self,
        cs: &CharsetInfo,
        mut func: impl FnMut(&mut usize, u16) -> bool,
        preaccept_data: impl Fn(usize, usize) -> bool,
    ) -> usize {
        let mut state = 0;
        if self.uca.tailored || cs.mbminlen != 1 || self.param.is_some() {
            loop {
                let weight = self.next();
                if weight < 0 || !func(&mut state, weight as u16) {
                    return state;
                }
            }
        }
        let Some(ascii_wpage) = self.uca.page900(0) else {
            return state;
        };
        loop {
            loop {
                let weight = self.more_weight();
                if weight < 0 {
                    break;
                }
                if !func(&mut state, weight as u16) {
                    return state;
                }
            }
            // Four characters from ' ' to '~' at a time: each has one weight at each level.
            while let Some(chunk) = self.s.first_chunk::<4>()
                && preaccept_data(state, 4)
            {
                let four_bytes = u32::from_le_bytes(*chunk);
                if (four_bytes.wrapping_add(0x0101_0101) | four_bytes.wrapping_sub(0x2020_2020)) & 0x8080_8080 != 0 {
                    break;
                }
                for &c in chunk {
                    func(&mut state, ascii_wpage.single(c).weight(self.weight_lv));
                }
                self.s = &self.s[4..];
            }
            let weight = self.next_raw();
            if weight < 0 || !func(&mut state, weight as u16) {
                return state;
            }
        }
    }
}

impl<M: MbWc, const LEVELS_FOR_COMPARE: u32> Scanner for Scanner900<'_, M, LEVELS_FOR_COMPARE> {
    #[inline(always)]
    fn weight_level(&self) -> u32 {
        self.weight_lv
    }

    #[inline(always)]
    fn next(&mut self) -> i32 {
        let Some(param) = self.param else {
            return self.next_raw();
        };
        if self.moved_weight != 0 {
            return std::mem::take(&mut self.moved_weight) as i32;
        }
        let mut weight = self.next_raw();
        if weight > 0 {
            if self.weight_lv == 0 && !param.reorder.is_empty() {
                weight = self.apply_reorder_param(param, weight as u16) as i32;
            }
            if param.case_first_upper && self.weight_lv == 2 && weight < 0x20 {
                // Unicode TR35, section 3.14.1; the weights of tailored characters have this already.
                let upper = matches!(weight, 0x08..=0x0C | 0x0E | 0x11 | 0x12 | 0x1D);
                weight |= if upper {
                    CASE_FIRST_UPPER_MASK
                } else {
                    CASE_FIRST_LOWER_MASK
                } as i32;
            }
        }
        weight
    }
}

/// Compares level by level; the string whose weights end first at a level is the smaller one.
#[inline(always)]
fn my_strnncoll_uca<S: Scanner>(levels: u32, mut s: S, mut t: S, t_is_prefix: bool) -> i32 {
    let (mut s_res, mut t_res) = (0, 0);
    for current_lv in 0..levels {
        loop {
            s_res = s.next();
            t_res = t.next();
            if s_res != t_res || s_res < 0 || s.weight_level() != current_lv || t.weight_level() != current_lv {
                break;
            }
        }
        if s.weight_level() == t.weight_level() {
            if s_res == t_res && s_res >= 0 {
                continue;
            }
            break;
        }
        if t.weight_level() > current_lv {
            // t has no more weights at this level, and s has.
            if !t_is_prefix {
                return 1;
            }
            loop {
                s_res = s.next();
                if s_res < 0 || s.weight_level() != current_lv {
                    break;
                }
            }
            if s_res < 0 {
                break;
            }
            continue;
        }
        return -1;
    }
    s_res - t_res
}

fn my_space_weight(cs: &CharsetInfo) -> i32 {
    let page = cs.uca().page(0x20).expect("a page of weights for ASCII");
    page.get(b' ') as i32
}

pub(crate) fn my_strnncoll_any_uca<M: MbWc>(m: M, cs: &CharsetInfo, s: &[u8], t: &[u8], t_is_prefix: bool) -> i32 {
    my_strnncoll_uca(1, ScannerAny::new(m, cs, s), ScannerAny::new(m, cs, t), t_is_prefix)
}

pub(crate) fn my_strnncollsp_any_uca<M: MbWc>(m: M, cs: &CharsetInfo, s: &[u8], t: &[u8]) -> i32 {
    let (mut s, mut t) = (ScannerAny::new(m, cs, s), ScannerAny::new(m, cs, t));
    let (mut s_res, mut t_res);
    loop {
        s_res = s.next();
        t_res = t.next();
        if s_res != t_res || s_res <= 0 {
            break;
        }
    }
    let (longer, res, sign) = if s_res > 0 && t_res < 0 {
        (&mut s, &mut s_res, 1)
    } else if s_res < 0 && t_res > 0 {
        (&mut t, &mut t_res, -1)
    } else {
        return s_res - t_res;
    };
    let space = my_space_weight(cs);
    while *res > 0 {
        if *res != space {
            return (*res - space) * sign;
        }
        *res = longer.next();
    }
    0
}

pub(crate) fn my_hash_sort_any_uca<M: MbWc>(m: M, cs: &CharsetInfo, s: &[u8], nr1: &mut u64, nr2: &mut u64) {
    let mut scanner = ScannerAny::new(m, cs, &s[..cs.lengthsp(s)]);
    loop {
        let weight = scanner.next();
        if weight <= 0 {
            return;
        }
        hash_add(nr1, nr2, weight as u64 >> 8);
        hash_add(nr1, nr2, weight as u64 & 0xFF);
    }
}

pub(crate) fn my_strnxfrm_any_uca<M: MbWc>(
    m: M,
    cs: &CharsetInfo,
    dst: &mut [u8],
    num_codepoints: u32,
    src: &[u8],
    flags: u32,
) -> usize {
    let mut scanner = ScannerAny::new(m, cs, src);
    let mut d = 0;
    while d < dst.len() {
        let weight = scanner.next();
        if weight <= 0 {
            break;
        }
        d = put_weight(dst, d, weight as u16);
    }
    if d < dst.len() {
        let space = my_space_weight(cs) as u16;
        let missing = num_codepoints.wrapping_sub(scanner.char_index) as usize;
        for _ in 0..missing.min((dst.len() - d) / 2) {
            d = put_weight(dst, d, space);
        }
        while flags & MY_STRXFRM_PAD_TO_MAXLEN != 0 && d < dst.len() {
            d = put_weight(dst, d, space);
        }
    }
    d
}

pub(crate) fn my_strnncoll_uca_900<M: MbWc>(m: M, cs: &CharsetInfo, s: &[u8], t: &[u8], t_is_prefix: bool) -> i32 {
    #[inline(always)]
    fn compare<M: MbWc, const LEVELS: u32>(m: M, cs: &CharsetInfo, s: &[u8], t: &[u8], t_is_prefix: bool) -> i32 {
        let scanners = [s, t].map(|s| Scanner900::<M, LEVELS>::new(m, cs, s));
        let [s, t] = scanners;
        my_strnncoll_uca(LEVELS, s, t, t_is_prefix)
    }
    match cs.levels_for_compare {
        1 => compare::<M, 1>(m, cs, s, t, t_is_prefix),
        2 => compare::<M, 2>(m, cs, s, t, t_is_prefix),
        4 => compare::<M, 4>(m, cs, s, t, t_is_prefix),
        _ => compare::<M, 3>(m, cs, s, t, t_is_prefix),
    }
}

/// A variation of FNV-1a over weights of 16 bits; it does not use the second number.
pub(crate) fn my_hash_sort_uca_900<M: MbWc>(m: M, cs: &CharsetInfo, s: &[u8], nr1: &mut u64) {
    #[inline(always)]
    fn hash<M: MbWc, const LEVELS: u32>(m: M, cs: &CharsetInfo, s: &[u8], nr1: &mut u64) {
        let mut h = *nr1 ^ 14695981039346656037;
        let add = |_: &mut usize, weight: u16| {
            h = (h ^ weight as u64).wrapping_mul(1099511628211);
            true
        };
        Scanner900::<M, LEVELS>::new(m, cs, s).for_each_weight(cs, add, |_, _| true);
        *nr1 = h;
    }
    match cs.levels_for_compare {
        1 => hash::<M, 1>(m, cs, s, nr1),
        2 => hash::<M, 2>(m, cs, s, nr1),
        4 => hash::<M, 4>(m, cs, s, nr1),
        _ => hash::<M, 3>(m, cs, s, nr1),
    }
}

pub(crate) fn my_strnxfrm_uca_900<M: MbWc>(m: M, cs: &CharsetInfo, dst: &mut [u8], src: &[u8], flags: u32) -> usize {
    #[inline(always)]
    fn transform<M: MbWc, const LEVELS: u32>(m: M, cs: &CharsetInfo, dst: &mut [u8], src: &[u8]) -> usize {
        let len = dst.len();
        let put = |d: &mut usize, weight: u16| {
            *d = put_weight(dst, *d, weight);
            *d < len
        };
        // As in MySQL there must be room behind the weights, so that `put` need not stop.
        Scanner900::<M, LEVELS>::new(m, cs, src).for_each_weight(cs, put, |d, weights| d + weights * 2 < len)
    }
    let len = dst.len() & !1;
    let dst = &mut dst[..len];
    if dst.is_empty() {
        return 0;
    }
    let d = match cs.levels_for_compare {
        1 => transform::<M, 1>(m, cs, dst, src),
        2 => transform::<M, 2>(m, cs, dst, src),
        4 => transform::<M, 4>(m, cs, dst, src),
        _ => transform::<M, 3>(m, cs, dst, src),
    };
    if flags & MY_STRXFRM_PAD_TO_MAXLEN != 0 {
        dst[d..].fill(0);
        return len;
    }
    d
}

pub(crate) fn my_strnxfrmlen_uca_900(cs: &CharsetInfo, len: usize) -> usize {
    // Eight weights are the most that a character has, and at the first level a moved one has another before it.
    let per_level = len.div_ceil(4) * 8;
    let reordered = cs.coll_param.is_some_and(|param| !param.reorder.is_empty()) as usize;
    let levels = cs.levels_for_compare as usize;
    (per_level * (levels + reordered) + levels - 1) * 2
}

/// Whether two characters have the same weights, for `LIKE`.
pub(crate) fn my_uca_equal(cs: &CharsetInfo, wc1: u32, wc2: u32) -> bool {
    if wc1 == wc2 {
        return true;
    }
    let uca = cs.uca();
    if wc1 > uca.maxchar || wc2 > uca.maxchar {
        return false;
    }
    if uca.version != UcaVersion::V900 {
        let (Some(page1), Some(page2)) = (uca.page(wc1), uca.page(wc2)) else {
            return false;
        };
        let weights = |entry: u16, wc: u32| match entry {
            ENTRY_IMPLICIT => (0, implicit_any(wc)),
            entry if entry > 0x8000 => ((entry & 0x7FFF) as u32, (0, 0)),
            entry => (0, (entry, 0)),
        };
        // Equal sequences are one in the pool.
        return weights(page1.get(wc1 as u8), wc1) == weights(page2.get(wc2 as u8), wc2);
    }
    let (Some(page1), Some(page2)) = (uca.page900(wc1), uca.page900(wc2)) else {
        return false;
    };
    let elements = |page: Page900, wc: u32| match page.get(wc as u8) {
        Entry900::One(ce) => (
            [(ce.primary(), ce.weight(1), ce.weight(2)), (0, 0, 0), (0, 0, 0)],
            1,
            None,
        ),
        Entry900::Many(place, count) => ([(0, 0, 0); 3], count, Some(place)),
        Entry900::Implicit => {
            let (weights, count) = implicit_900(uca, cs.coll_param, wc);
            (weights, count, None)
        }
    };
    let (a, b) = (elements(page1, wc1), elements(page2, wc2));
    (0..cs.levels_for_compare as u32).all(|level| {
        let weights = |(own, count, place): ([(u16, u16, u16); 3], u32, Option<u32>)| {
            (0..count)
                .map(move |i| match (place, level) {
                    (Some(place), _) => pool900(place + i).weight(level),
                    (None, 0) => own[i as usize].0,
                    (None, 1) => own[i as usize].1,
                    (None, _) => own[i as usize].2,
                })
                .filter(|&weight| weight != 0)
        };
        weights(a).eq(weights(b))
    })
}

/// `my_strnncollsp` of `utf8mb4_0900_bin` is `my_strnncoll_mb_bin`; its weights are its bytes.
pub(crate) fn my_strnxfrm_utf8mb4_0900_bin(dst: &mut [u8], src: &[u8], flags: u32) -> usize {
    let len = src.len().min(dst.len());
    dst[..len].copy_from_slice(&src[..len]);
    if flags & MY_STRXFRM_PAD_TO_MAXLEN != 0 {
        dst[len..].fill(0);
        return dst.len();
    }
    len
}
