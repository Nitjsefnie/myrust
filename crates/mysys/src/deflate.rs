// Copyright (C) 1995-2025 Jean-loup Gailly and Mark Adler
// Ported from zlib 1.3 (deflate.c, trees.c, compress.c) as MySQL 9.7.4 bundles it.

//! `compress`: zlib's own bytes at its default level, since a client sees them (`COMPRESS()`). Reading them needs no port.

const W_SIZE: usize = 1 << 15;
const HASH_SHIFT: u32 = 5;
const MIN_MATCH: usize = 3;
const MAX_MATCH: usize = 258;
const MIN_LOOKAHEAD: usize = MAX_MATCH + MIN_MATCH + 1;
const MAX_DIST: usize = W_SIZE - MIN_LOOKAHEAD;
/// Matches of the least length further away than this are no gain.
const TOO_FAR: usize = 4096;
const LIT_BUFSIZE: usize = 1 << 14;
// `configuration_table[6]`
const GOOD_MATCH: usize = 8;
const MAX_LAZY: usize = 16;
const NICE_MATCH: usize = 128;
const MAX_CHAIN: u32 = 128;

const LITERALS: usize = 256;
const END_BLOCK: usize = 256;
const L_CODES: usize = LITERALS + 1 + 29;
const D_CODES: usize = 30;
const BL_CODES: usize = 19;
const HEAP_SIZE: usize = 2 * L_CODES + 1;
const REP_3_6: usize = 16;
const REPZ_3_10: usize = 17;
const REPZ_11_138: usize = 18;

const EXTRA_LBITS: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const EXTRA_DBITS: [u8; D_CODES] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13, 13,
];
const EXTRA_BLBITS: [u8; BL_CODES] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 3, 7];
const BL_ORDER: [usize; BL_CODES] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];

/// `ct_data`: the frequency of a symbol, then its code; its father in the tree, then the length of its code.
#[derive(Clone, Copy, Default)]
struct CtData {
    fc: u16,
    dl: u16,
}

/// `tr_static_init`
struct Static {
    ltree: [CtData; L_CODES + 2],
    dtree: [CtData; D_CODES],
    length_code: [u8; 256],
    base_length: [u16; 29],
    dist_code: [u8; 512],
    base_dist: [u16; D_CODES],
}

fn bi_reverse(code: u16, len: u16) -> u16 {
    code.reverse_bits() >> (16 - len)
}

fn gen_codes(tree: &mut [CtData], max_code: usize, bl_count: &[u16; 16]) {
    let mut next_code = [0u16; 16];
    let mut code = 0u16;
    for bits in 1..16 {
        code = code.wrapping_add(bl_count[bits - 1]) << 1;
        next_code[bits] = code;
    }
    for node in &mut tree[..=max_code] {
        if node.dl != 0 {
            let next = &mut next_code[node.dl as usize];
            node.fc = bi_reverse(*next, node.dl);
            *next = next.wrapping_add(1);
        }
    }
}

fn tables() -> &'static Static {
    static TABLES: std::sync::LazyLock<Static> = std::sync::LazyLock::new(|| {
        let mut t = Static {
            ltree: [CtData::default(); L_CODES + 2],
            dtree: [CtData::default(); D_CODES],
            length_code: [0; 256],
            base_length: [0; 29],
            dist_code: [0; 512],
            base_dist: [0; D_CODES],
        };
        let mut length = 0;
        for code in 0..28 {
            t.base_length[code] = length as u16;
            for _ in 0..1 << EXTRA_LBITS[code] {
                t.length_code[length] = code as u8;
                length += 1;
            }
        }
        t.length_code[255] = 28;
        let mut dist = 0;
        for code in 0..16 {
            t.base_dist[code] = dist as u16;
            for _ in 0..1 << EXTRA_DBITS[code] {
                t.dist_code[dist] = code as u8;
                dist += 1;
            }
        }
        dist >>= 7;
        for code in 16..D_CODES {
            t.base_dist[code] = (dist << 7) as u16;
            for _ in 0..1 << (EXTRA_DBITS[code] - 7) {
                t.dist_code[256 + dist] = code as u8;
                dist += 1;
            }
        }
        let mut bl_count = [0u16; 16];
        for (n, node) in t.ltree.iter_mut().enumerate() {
            node.dl = match n {
                0..=143 | 280.. => 8,
                144..=255 => 9,
                _ => 7,
            };
            bl_count[node.dl as usize] += 1;
        }
        gen_codes(&mut t.ltree, L_CODES + 1, &bl_count);
        for (n, node) in t.dtree.iter_mut().enumerate() {
            *node = CtData {
                fc: bi_reverse(n as u16, 5),
                dl: 5,
            };
        }
        t
    });
    &TABLES
}

impl Static {
    fn d_code(&self, dist: usize) -> usize {
        (if dist < 256 {
            self.dist_code[dist]
        } else {
            self.dist_code[256 + (dist >> 7)]
        }) as usize
    }
}

/// `static_tree_desc`
#[derive(Clone, Copy)]
enum Desc {
    L,
    D,
    Bl,
}

struct State<'a> {
    input: &'a [u8],
    out: Vec<u8>,
    bi_buf: u64,
    bi_valid: u32,

    window: Vec<u8>,
    prev: Vec<u16>,
    head: Vec<u16>,
    ins_h: usize,
    block_start: isize,
    match_length: usize,
    prev_match: usize,
    match_available: bool,
    strstart: usize,
    match_start: usize,
    lookahead: usize,
    prev_length: usize,

    /// `sym_buf`: distance, 0 for a literal, and the literal or the length.
    sym_buf: Vec<(u16, u8)>,
    ltree: [CtData; HEAP_SIZE],
    dtree: [CtData; 2 * D_CODES + 1],
    bl_tree: [CtData; 2 * BL_CODES + 1],
    bl_count: [u16; 16],
    heap: [usize; HEAP_SIZE],
    heap_len: usize,
    heap_max: usize,
    depth: [u8; HEAP_SIZE],
    opt_len: usize,
    static_len: usize,
}

impl State<'_> {
    fn send_bits(&mut self, value: u16, length: u32) {
        self.bi_buf |= (value as u64) << self.bi_valid;
        self.bi_valid += length;
        while self.bi_valid >= 8 {
            self.out.push(self.bi_buf as u8);
            self.bi_buf >>= 8;
            self.bi_valid -= 8;
        }
    }

    fn bi_windup(&mut self) {
        if self.bi_valid > 0 {
            self.out.push(self.bi_buf as u8);
        }
        self.bi_buf = 0;
        self.bi_valid = 0;
    }

    fn fill_window(&mut self) {
        loop {
            let mut more = 2 * W_SIZE - self.lookahead - self.strstart;
            if self.strstart >= W_SIZE + MAX_DIST {
                self.window.copy_within(W_SIZE.., 0);
                self.match_start = self.match_start.wrapping_sub(W_SIZE);
                self.strstart -= W_SIZE;
                self.block_start -= W_SIZE as isize;
                for place in self.head.iter_mut().chain(&mut self.prev) {
                    *place = place.saturating_sub(W_SIZE as u16);
                }
                more += W_SIZE;
            }
            if self.input.is_empty() {
                break;
            }
            let was_short = self.lookahead < MIN_MATCH;
            let n = more.min(self.input.len());
            let (now, later) = self.input.split_at(n);
            let at = self.strstart + self.lookahead;
            self.window[at..at + n].copy_from_slice(now);
            self.input = later;
            self.lookahead += n;
            if was_short && self.lookahead >= MIN_MATCH {
                self.ins_h = self.window[self.strstart] as usize;
                self.update_hash(self.strstart + 1);
            }
            if self.lookahead >= MIN_LOOKAHEAD || self.input.is_empty() {
                break;
            }
        }
    }

    fn update_hash(&mut self, at: usize) {
        self.ins_h = ((self.ins_h << HASH_SHIFT) ^ self.window[at] as usize) & (W_SIZE - 1);
    }

    /// `INSERT_STRING`: the last string with the same first bytes.
    fn insert_string(&mut self, at: usize) -> usize {
        self.update_hash(at + MIN_MATCH - 1);
        let head = std::mem::replace(&mut self.head[self.ins_h], at as u16);
        self.prev[at & (W_SIZE - 1)] = head;
        head as usize
    }

    fn longest_match(&mut self, mut cur_match: usize) -> usize {
        let scan = self.strstart;
        let mut best_len = self.prev_length;
        let mut chain_length = if self.prev_length >= GOOD_MATCH {
            MAX_CHAIN >> 2
        } else {
            MAX_CHAIN
        };
        let limit = self.strstart.saturating_sub(MAX_DIST);
        let nice_match = NICE_MATCH.min(self.lookahead);
        let w = &self.window;
        let longest = MAX_MATCH.min(w.len() - scan);
        loop {
            let is_better =
                w[cur_match + best_len] == w[scan + best_len] && w[cur_match + best_len - 1] == w[scan + best_len - 1];
            if is_better && w[cur_match..cur_match + 2] == w[scan..scan + 2] {
                let same = w[cur_match..].iter().zip(&w[scan..scan + longest]);
                let len = same.take_while(|(a, b)| a == b).count();
                if len > best_len {
                    self.match_start = cur_match;
                    best_len = len;
                    if len >= nice_match {
                        break;
                    }
                }
            }
            cur_match = self.prev[cur_match & (W_SIZE - 1)] as usize;
            chain_length -= 1;
            if cur_match <= limit || chain_length == 0 {
                break;
            }
        }
        best_len.min(self.lookahead)
    }

    /// `_tr_tally`: whether the block is full.
    fn tally(&mut self, dist: usize, lc: usize) -> bool {
        self.sym_buf.push((dist as u16, lc as u8));
        if dist == 0 {
            self.ltree[lc].fc += 1;
        } else {
            let t = tables();
            self.ltree[t.length_code[lc] as usize + LITERALS + 1].fc += 1;
            self.dtree[t.d_code(dist - 1)].fc += 1;
        }
        self.sym_buf.len() == LIT_BUFSIZE - 1
    }

    fn deflate_slow(&mut self) {
        loop {
            if self.lookahead < MIN_LOOKAHEAD {
                self.fill_window();
                if self.lookahead == 0 {
                    break;
                }
            }
            let hash_head = if self.lookahead >= MIN_MATCH {
                self.insert_string(self.strstart)
            } else {
                0
            };
            self.prev_length = self.match_length;
            self.prev_match = self.match_start;
            self.match_length = MIN_MATCH - 1;
            if hash_head != 0 && self.prev_length < MAX_LAZY && self.strstart - hash_head <= MAX_DIST {
                self.match_length = self.longest_match(hash_head);
                if self.match_length == MIN_MATCH && self.strstart - self.match_start > TOO_FAR {
                    self.match_length = MIN_MATCH - 1;
                }
            }
            if self.prev_length >= MIN_MATCH && self.match_length <= self.prev_length {
                let max_insert = self.strstart + self.lookahead - MIN_MATCH;
                let dist = (self.strstart - 1).wrapping_sub(self.prev_match);
                let is_full = self.tally(dist, self.prev_length - MIN_MATCH);
                self.lookahead -= self.prev_length - 1;
                for _ in 0..self.prev_length - 2 {
                    self.strstart += 1;
                    if self.strstart <= max_insert {
                        self.insert_string(self.strstart);
                    }
                }
                self.match_available = false;
                self.match_length = MIN_MATCH - 1;
                self.strstart += 1;
                if is_full {
                    self.flush_block(false);
                }
                continue;
            }
            if self.match_available && self.tally(0, self.window[self.strstart - 1] as usize) {
                self.flush_block(false);
            }
            self.match_available = true;
            self.strstart += 1;
            self.lookahead -= 1;
        }
        if self.match_available {
            self.tally(0, self.window[self.strstart - 1] as usize);
        }
        self.flush_block(true);
    }

    fn init_block(&mut self) {
        self.ltree[..L_CODES].iter_mut().for_each(|n| n.fc = 0);
        self.dtree[..D_CODES].iter_mut().for_each(|n| n.fc = 0);
        self.bl_tree[..BL_CODES].iter_mut().for_each(|n| n.fc = 0);
        self.ltree[END_BLOCK].fc = 1;
        self.opt_len = 0;
        self.static_len = 0;
        self.sym_buf.clear();
    }

    fn tree(&mut self, desc: Desc) -> &mut [CtData] {
        match desc {
            Desc::L => &mut self.ltree,
            Desc::D => &mut self.dtree,
            Desc::Bl => &mut self.bl_tree,
        }
    }

    fn pqdownheap(&mut self, desc: Desc, mut k: usize) {
        let v = self.heap[k];
        let State {
            heap,
            heap_len,
            depth,
            ltree,
            dtree,
            bl_tree,
            ..
        } = self;
        let tree: &[CtData] = match desc {
            Desc::L => ltree,
            Desc::D => dtree,
            Desc::Bl => bl_tree,
        };
        let smaller = |n: usize, m: usize| (tree[n].fc, depth[n]) <= (tree[m].fc, depth[m]);
        let mut j = k << 1;
        while j <= *heap_len {
            if j < *heap_len && smaller(heap[j + 1], heap[j]) {
                j += 1;
            }
            if smaller(v, heap[j]) {
                break;
            }
            heap[k] = heap[j];
            k = j;
            j <<= 1;
        }
        heap[k] = v;
    }

    /// Makes the codes of a tree from its frequencies. Gives the largest symbol used.
    fn build_tree(&mut self, desc: Desc) -> usize {
        let elems = match desc {
            Desc::L => L_CODES,
            Desc::D => D_CODES,
            Desc::Bl => BL_CODES,
        };
        let static_len = |n: usize| match desc {
            Desc::L => tables().ltree[n].dl as usize,
            Desc::D => 5,
            Desc::Bl => 0,
        };
        let mut max_code = 0;
        self.heap_len = 0;
        self.heap_max = HEAP_SIZE;
        for n in 0..elems {
            if self.tree(desc)[n].fc != 0 {
                self.heap_len += 1;
                self.heap[self.heap_len] = n;
                self.depth[n] = 0;
                max_code = n;
            } else {
                self.tree(desc)[n].dl = 0;
            }
        }
        while self.heap_len < 2 {
            // Only the tree of distances can be so small.
            let none_yet = self.heap_len == 0;
            let node = if none_yet {
                0
            } else if max_code < 2 {
                max_code += 1;
                max_code
            } else {
                0
            };
            self.heap_len += 1;
            self.heap[self.heap_len] = node;
            self.tree(desc)[node].fc = 1;
            self.depth[node] = 0;
            self.opt_len = self.opt_len.wrapping_sub(1);
            self.static_len = self.static_len.wrapping_sub(static_len(node));
        }
        for n in (1..=self.heap_len / 2).rev() {
            self.pqdownheap(desc, n);
        }
        let mut node = elems;
        loop {
            let n = self.heap[1];
            self.heap[1] = self.heap[self.heap_len];
            self.heap_len -= 1;
            self.pqdownheap(desc, 1);
            let m = self.heap[1];
            self.heap[self.heap_max - 1] = n;
            self.heap[self.heap_max - 2] = m;
            self.heap_max -= 2;
            self.depth[node] = self.depth[n].max(self.depth[m]) + 1;
            let tree = self.tree(desc);
            tree[node].fc = tree[n].fc.wrapping_add(tree[m].fc);
            tree[n].dl = node as u16;
            tree[m].dl = node as u16;
            self.heap[1] = node;
            node += 1;
            self.pqdownheap(desc, 1);
            if self.heap_len < 2 {
                break;
            }
        }
        self.heap_max -= 1;
        self.heap[self.heap_max] = self.heap[1];
        self.gen_bitlen(desc, max_code, static_len);
        let bl_count = self.bl_count;
        gen_codes(self.tree(desc), max_code, &bl_count);
        max_code
    }

    fn gen_bitlen(&mut self, desc: Desc, max_code: usize, static_len: impl Fn(usize) -> usize) {
        let (extra, base, max_length): (&[u8], usize, usize) = match desc {
            Desc::L => (&EXTRA_LBITS, LITERALS + 1, 15),
            Desc::D => (&EXTRA_DBITS, 0, 15),
            Desc::Bl => (&EXTRA_BLBITS, 0, 7),
        };
        self.bl_count = [0; 16];
        let root = self.heap[self.heap_max];
        self.tree(desc)[root].dl = 0;
        let mut overflow = 0i32;
        for h in self.heap_max + 1..HEAP_SIZE {
            let n = self.heap[h];
            let tree = self.tree(desc);
            let mut bits = tree[tree[n].dl as usize].dl as usize + 1;
            if bits > max_length {
                bits = max_length;
                overflow += 1;
            }
            tree[n].dl = bits as u16;
            let f = tree[n].fc as usize;
            if n > max_code {
                continue;
            }
            self.bl_count[bits] += 1;
            let xbits = if n >= base { extra[n - base] as usize } else { 0 };
            self.opt_len = self.opt_len.wrapping_add(f * (bits + xbits));
            if !matches!(desc, Desc::Bl) {
                self.static_len = self.static_len.wrapping_add(f * (static_len(n) + xbits));
            }
        }
        if overflow == 0 {
            return;
        }
        while overflow > 0 {
            let mut bits = max_length - 1;
            while self.bl_count[bits] == 0 {
                bits -= 1;
            }
            self.bl_count[bits] -= 1;
            self.bl_count[bits + 1] += 2;
            self.bl_count[max_length] -= 1;
            overflow -= 2;
        }
        let mut h = HEAP_SIZE;
        for bits in (1..=max_length).rev() {
            let mut n = self.bl_count[bits];
            while n != 0 {
                h -= 1;
                let m = self.heap[h];
                if m > max_code {
                    continue;
                }
                let node = &mut self.tree(desc)[m];
                let (was, f) = (node.dl as usize, node.fc as usize);
                node.dl = bits as u16;
                self.opt_len = self.opt_len.wrapping_add(bits.wrapping_sub(was).wrapping_mul(f));
                n -= 1;
            }
        }
    }

    /// `scan_tree`, `send_tree`: the lengths of the codes with repetitions put together.
    fn each_length(&self, desc: Desc, max_code: usize) -> Vec<(usize, u16, u32)> {
        let tree: &[CtData] = if matches!(desc, Desc::L) {
            &self.ltree
        } else {
            &self.dtree
        };
        let mut out = Vec::new();
        let mut prevlen = usize::MAX;
        let mut nextlen = tree[0].dl as usize;
        let mut count = 0;
        let limits = |next: usize, cur: usize| match next {
            0 => (138, 3),
            _ if next == cur => (6, 3),
            _ => (7, 4),
        };
        let (mut max_count, mut min_count) = limits(nextlen, usize::MAX);
        for n in 0..=max_code {
            let curlen = nextlen;
            nextlen = if n == max_code { 0xffff } else { tree[n + 1].dl as usize };
            count += 1;
            if count < max_count && curlen == nextlen {
                continue;
            }
            if count < min_count {
                out.extend(std::iter::repeat_n((curlen, 0, 0), count));
            } else if curlen != 0 {
                if curlen != prevlen {
                    out.push((curlen, 0, 0));
                    count -= 1;
                }
                out.push((REP_3_6, count as u16 - 3, 2));
            } else if count <= 10 {
                out.push((REPZ_3_10, count as u16 - 3, 3));
            } else {
                out.push((REPZ_11_138, count as u16 - 11, 7));
            }
            count = 0;
            prevlen = curlen;
            (max_count, min_count) = limits(nextlen, curlen);
        }
        out
    }

    fn compress_block(&mut self, is_static: bool) {
        let t = tables();
        let symbols = std::mem::take(&mut self.sym_buf);
        let code = |s: &Self, n: usize| if is_static { t.ltree[n] } else { s.ltree[n] };
        for &(dist, lc) in &symbols {
            if dist == 0 {
                let c = code(self, lc as usize);
                self.send_bits(c.fc, c.dl.into());
                continue;
            }
            let length = t.length_code[lc as usize] as usize;
            let c = code(self, length + LITERALS + 1);
            self.send_bits(c.fc, c.dl.into());
            if EXTRA_LBITS[length] != 0 {
                self.send_bits(lc as u16 - t.base_length[length], EXTRA_LBITS[length].into());
            }
            let dist = dist - 1;
            let place = t.d_code(dist as usize);
            let c = if is_static { t.dtree[place] } else { self.dtree[place] };
            self.send_bits(c.fc, c.dl.into());
            if EXTRA_DBITS[place] != 0 {
                self.send_bits(dist - t.base_dist[place], EXTRA_DBITS[place].into());
            }
        }
        let c = code(self, END_BLOCK);
        self.send_bits(c.fc, c.dl.into());
        self.sym_buf = symbols;
    }

    /// `_tr_flush_block`: the block is written in the shortest of three ways.
    fn flush_block(&mut self, last: bool) {
        let stored_len = (self.strstart as isize - self.block_start) as usize;
        let l_max = self.build_tree(Desc::L);
        let d_max = self.build_tree(Desc::D);
        let lengths = [self.each_length(Desc::L, l_max), self.each_length(Desc::D, d_max)].concat();
        for &(symbol, _, _) in &lengths {
            self.bl_tree[symbol].fc += 1;
        }
        self.build_tree(Desc::Bl);
        let mut max_blindex = BL_CODES - 1;
        while max_blindex >= 3 && self.bl_tree[BL_ORDER[max_blindex]].dl == 0 {
            max_blindex -= 1;
        }
        self.opt_len = self.opt_len.wrapping_add(3 * (max_blindex + 1) + 5 + 5 + 4);
        let static_lenb = (self.static_len + 3 + 7) >> 3;
        let opt_lenb = static_lenb.min((self.opt_len + 3 + 7) >> 3);
        if stored_len + 4 <= opt_lenb && self.block_start >= 0 {
            self.send_bits(last as u16, 3);
            self.bi_windup();
            self.out.extend_from_slice(&(stored_len as u16).to_le_bytes());
            self.out.extend_from_slice(&(!(stored_len as u16)).to_le_bytes());
            let start = self.block_start as usize;
            self.out.extend_from_slice(&self.window[start..start + stored_len]);
        } else if static_lenb == opt_lenb {
            self.send_bits((1 << 1) + last as u16, 3);
            self.compress_block(true);
        } else {
            self.send_bits((2 << 1) + last as u16, 3);
            self.send_bits((l_max + 1 - 257) as u16, 5);
            self.send_bits(d_max as u16, 5);
            self.send_bits((max_blindex + 1 - 4) as u16, 4);
            for place in &BL_ORDER[..=max_blindex] {
                self.send_bits(self.bl_tree[*place].dl, 3);
            }
            for (symbol, extra, bits) in lengths {
                let c = self.bl_tree[symbol];
                self.send_bits(c.fc, c.dl.into());
                self.send_bits(extra, bits);
            }
            self.compress_block(false);
        }
        self.init_block();
        if last {
            self.bi_windup();
        }
        self.block_start = self.strstart as isize;
    }
}

/// `adler32`
fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    // As many bytes as leave no overflow.
    for part in data.chunks(5552) {
        for &byte in part {
            a += byte as u32;
            b += a;
        }
        a %= 65521;
        b %= 65521;
    }
    b << 16 | a
}

/// `compressBound`
pub fn compress_bound(source_len: u64) -> u64 {
    source_len + (source_len >> 12) + (source_len >> 14) + (source_len >> 25) + 13
}

/// `compress`: in the format of zlib, at level 6.
pub fn compress(source: &[u8]) -> Vec<u8> {
    let mut s = State {
        input: source,
        out: vec![0x78, 0x9c],
        bi_buf: 0,
        bi_valid: 0,
        window: vec![0; 2 * W_SIZE],
        prev: vec![0; W_SIZE],
        head: vec![0; W_SIZE],
        ins_h: 0,
        block_start: 0,
        match_length: MIN_MATCH - 1,
        prev_match: 0,
        match_available: false,
        strstart: 0,
        match_start: 0,
        lookahead: 0,
        prev_length: MIN_MATCH - 1,
        sym_buf: Vec::new(),
        ltree: [CtData::default(); HEAP_SIZE],
        dtree: [CtData::default(); 2 * D_CODES + 1],
        bl_tree: [CtData::default(); 2 * BL_CODES + 1],
        bl_count: [0; 16],
        heap: [0; HEAP_SIZE],
        heap_len: 0,
        heap_max: 0,
        depth: [0; HEAP_SIZE],
        opt_len: 0,
        static_len: 0,
    };
    s.init_block();
    s.deflate_slow();
    s.out.extend_from_slice(&adler32(source).to_be_bytes());
    s.out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The bytes that MySQL 9.7.4 gives for `COMPRESS(...)`; of long ones their number and `adler32`.
    #[test]
    fn bytes_are_zlibs() {
        let hex = |b: &[u8]| b.iter().map(|b| format!("{b:02x}")).collect::<String>();
        for line in include_str!("../tests/deflate.tsv").lines() {
            let (name, expected) = line.split_once('\t').expect("two columns");
            let (what, n) = name.split_once(' ').expect("two words");
            let n: usize = n.parse().expect("a number");
            let data: Vec<u8> = match what {
                "a" => vec![b'a'; n],
                "numbers" => (0..n).flat_map(|i| i.to_string().into_bytes()).collect(),
                _ => (0..n).map(|i| ((i * i * 7919 + i / 3) % 251) as u8).collect(),
            };
            let got = compress(&data);
            let sum = format!("{} {}", got.len(), adler32(&got));
            assert_eq!(if got.len() < 60 { hex(&got) } else { sum }, expected, "{name}");
        }
    }
}
