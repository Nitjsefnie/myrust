// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/myisam/mi_search.cc.

//! Looking for keys in the trees, and how keys lie in a page: whole, or without what they have in common with the key before.

use crate::my_compare::ha_key_cmp;
use crate::myisamdef::*;
use errors::HaError;
use handler::*;

/// Where `bin_search` ended: the order of the key there with the one that was looked for, its place, and whether it is the last of the page.
#[derive(Clone, Copy, Debug)]
pub struct Found {
    pub flag: i32,
    pub keypos: usize,
    pub last_key: bool,
}

/// `MI_KEY_PARAM`: how a key is to be stored between two others.
#[derive(Clone, Copy, Debug, Default)]
pub struct KeyParam {
    pub ref_length: usize,
    key_length: usize,
    n_ref_length: usize,
    n_length: usize,
    pub totlength: usize,
    part_of_prev_key: usize,
    prev_length: usize,
    pack_marker: usize,
    /// Where the bytes of the key and of the one before it begin that are stored.
    key: usize,
    prev_key: usize,
    /// The key behind it is changed too.
    has_next: bool,
    store_not_null: usize,
}

/// `_mi_kpos`: the page that the pointer before `after_key` names.
#[inline]
pub fn kpos(nod_flag: usize, page: &[u8], after_key: usize) -> u64 {
    if nod_flag == 0 {
        return HA_OFFSET_ERROR;
    }
    mi_korr(&page[after_key - nod_flag..after_key]) * MI_MIN_KEY_BLOCK_LENGTH as u64
}

/// A length, and how many bytes it took (`get_key_pack_length`).
fn get_key_pack_length(key: &[u8], pos: &mut usize) -> (usize, usize) {
    let start = *pos;
    let length = get_key_length(key, pos);
    (length, *pos - start)
}

impl MyisamShare {
    /// `_mi_kpointer`
    #[inline]
    pub fn kpointer(&self, buff: &mut [u8], page: u64) {
        mi_store(
            &mut buff[..self.base.key_reflength],
            page / MI_MIN_KEY_BLOCK_LENGTH as u64,
        );
    }

    /// `_mi_dpos`: the row that the pointer before `after_key` names.
    #[inline]
    pub fn dpos(&self, key: &[u8], after_key: usize) -> u64 {
        let pos = mi_korr(&key[after_key - self.base.rec_reflength..after_key]);
        if self.is_packed() {
            pos
        } else {
            pos.wrapping_mul(self.base.pack_reclength as u64)
        }
    }

    /// `_mi_rec_pos`: the same of a pointer in the data file, which may say that there is none.
    pub fn rec_pos(&self, pointer: &[u8]) -> u64 {
        if pointer.iter().all(|&b| b == 255) {
            return HA_OFFSET_ERROR;
        }
        self.dpos(pointer, pointer.len())
    }

    /// `_mi_dpointer`
    #[inline]
    pub fn dpointer(&self, buff: &mut [u8], mut pos: u64) {
        if !self.is_packed() && pos != HA_OFFSET_ERROR {
            pos /= self.base.pack_reclength as u64;
        }
        mi_store(buff, pos);
    }
}

impl MiKeydef {
    /// `get_key`: takes the key at `*page_pos` over `key`, which holds the one before it. `None`: the page is broken. The length is that of the
    /// key with the pointer to its row; a pointer to a page follows it.
    #[inline]
    pub fn get_key(&self, nod_flag: usize, page: &[u8], page_pos: &mut usize, key: &mut [u8]) -> Option<usize> {
        match self.pack {
            PackKind::Static => {
                let end = *page_pos + self.keylength + nod_flag;
                key[..self.keylength + nod_flag].copy_from_slice(page.get(*page_pos..end)?);
                *page_pos = end;
                Some(self.keylength)
            }
            PackKind::BinPack => self.get_binary_pack_key(nod_flag, page, page_pos, key),
            _ => self.get_pack_key(nod_flag, page, page_pos, key),
        }
    }

    /// `_mi_get_pack_key`
    fn get_pack_key(&self, nod_flag: usize, page: &[u8], page_pos: &mut usize, key: &mut [u8]) -> Option<usize> {
        let (mut pos, mut end) = (*page_pos, 0);
        let (&last, segs) = self.seg.split_last()?;
        for seg in segs {
            let mut length;
            if seg.flag & SEG_PACK_KEY != 0 {
                let packed = *page.get(pos)? & 128 != 0;
                if seg.length >= 127 {
                    length = mi_korr(page.get(pos..pos + 2)?) as usize & 32767;
                    pos += 2;
                } else {
                    length = usize::from(page[pos] & 127);
                    pos += 1;
                }
                if packed {
                    if length > seg.length {
                        return None;
                    }
                    if seg.flag & HA_NULL_PART != 0 {
                        // The key before was not NULL, or this one would not lean on it.
                        key[end] = 1;
                        end += 1;
                    }
                    if length == 0 {
                        // The same as in the key before.
                        length = get_key_length(key, &mut end);
                        end += length;
                        if length > seg.length {
                            return None;
                        }
                        continue;
                    }
                    let rest = get_key_length(page, &mut pos);
                    let total = rest + length;
                    if total > seg.length {
                        return None;
                    }
                    let old_pack = if key[end] == 255 { 3 } else { 1 };
                    let pack = get_pack_length(total);
                    if old_pack != pack {
                        key.copy_within(end + old_pack..end + old_pack + length, end + pack);
                    }
                    store_key_length(key, &mut end, total);
                    end += length;
                    key[end..end + rest].copy_from_slice(page.get(pos..pos + rest)?);
                    pos += rest;
                    end += rest;
                    continue;
                }
                if seg.flag & HA_NULL_PART != 0 {
                    key[end] = u8::from(length != 0);
                    end += 1;
                    if length == 0 {
                        continue;
                    }
                    length -= 1;
                }
                if length > seg.length {
                    return None;
                }
                store_key_length(key, &mut end, length);
            } else {
                if seg.flag & HA_NULL_PART != 0 {
                    key[end] = *page.get(pos)?;
                    pos += 1;
                    end += 1;
                    if key[end - 1] == 0 {
                        continue;
                    }
                }
                length = seg.length;
                if seg.has_length() {
                    let mut behind = pos;
                    page.get(pos..pos + 3)?;
                    length = get_key_length(page, &mut behind);
                    if length > seg.length {
                        return None;
                    }
                    length += behind - pos;
                }
            }
            key[end..end + length].copy_from_slice(page.get(pos..pos + length)?);
            end += length;
            pos += length;
        }
        let length = last.length + nod_flag;
        key[end..end + length].copy_from_slice(page.get(pos..pos + length)?);
        *page_pos = pos + length;
        Some(end + last.length)
    }

    /// `_mi_get_binary_pack_key`: the first bytes are those of the key before, and stand in `key` already.
    fn get_binary_pack_key(&self, nod_flag: usize, page: &[u8], page_pos: &mut usize, key: &mut [u8]) -> Option<usize> {
        let mut pos = *page_pos;
        let prefix = get_key_length(page, &mut pos);
        if prefix > self.maxlength {
            return None;
        }
        // Takes the bytes from `from` on as far as they are not in the prefix.
        let fetch = |key: &mut [u8], from: usize, length: usize| {
            let (from, end) = (from.max(prefix), from + length);
            if from < end {
                key[from..end].copy_from_slice(page.get(pos + from - prefix..pos + end - prefix)?);
            }
            Some(())
        };
        let (&last, segs) = self.seg.split_last()?;
        let mut end = 0;
        for seg in segs {
            if seg.flag & HA_NULL_PART != 0 {
                fetch(key, end, 1)?;
                end += 1;
                if key[end - 1] == 0 {
                    continue;
                }
            }
            let mut length = seg.length;
            if seg.has_length() {
                fetch(key, end, 1)?;
                if key[end] == 255 {
                    fetch(key, end + 1, 2)?;
                }
                length = get_key_length(key, &mut end);
                if length > seg.length {
                    return None;
                }
            }
            fetch(key, end, length)?;
            end += length;
        }
        let length = last.length + nod_flag;
        if prefix > end + length {
            return None;
        }
        fetch(key, end, length)?;
        *page_pos = pos + end + length - prefix;
        Some(end + last.length)
    }

    /// `bin_search`: the first key of the page that is not less than `key`; `buff` gets the one before it, or itself if it is equal. `None`: the
    /// page is broken.
    ///
    /// shortcut: `_mi_prefix_search`, which finds the same without unpacking each key, is not ported; worth doing for big tables with long texts.
    pub fn bin_search(
        &self,
        nod_flag: usize,
        page: &[u8],
        key: &[u8],
        key_len: usize,
        comp_flag: u32,
        buff: &mut [u8],
    ) -> Option<Found> {
        let used = mi_getint(page);
        let first = 2 + nod_flag;
        if self.search != SearchKind::Bin {
            return self.seq_search(nod_flag, page, used, key, key_len, comp_flag, buff);
        }
        // `_mi_bin_search`
        let totlength = self.keylength + nod_flag;
        let compare = |n: usize| ha_key_cmp(&self.seg, &page[first + n * totlength..], key, key_len, comp_flag);
        let mut flag = 0;
        let (mut start, mut mid) = (0, 1);
        let save_end = ((used.checked_sub(first)?) / totlength).checked_sub(1)?;
        let mut end = save_end;
        while start != end {
            mid = (start + end) / 2;
            flag = compare(mid);
            if flag >= 0 {
                end = mid;
            } else {
                start = mid + 1;
            }
        }
        if mid != start {
            flag = compare(start);
        }
        if flag < 0 {
            start += 1;
        }
        Some(Found {
            flag,
            keypos: first + start * totlength,
            last_key: end == save_end,
        })
    }

    /// `_mi_seq_search`
    #[allow(clippy::too_many_arguments)]
    fn seq_search(
        &self,
        nod_flag: usize,
        page: &[u8],
        end: usize,
        key: &[u8],
        key_len: usize,
        comp_flag: u32,
        buff: &mut [u8],
    ) -> Option<Found> {
        let mut t_buff: KeyBuff = [0; MI_MAX_KEY_BUFF];
        let mut pos = 2 + nod_flag;
        let mut keypos = pos;
        let (mut flag, mut length) = (0, 0);
        while pos < end {
            length = self.get_key(nod_flag, page, &mut pos, &mut t_buff)?;
            if pos > end {
                return None;
            }
            flag = ha_key_cmp(&self.seg, &t_buff, key, key_len, comp_flag);
            if flag >= 0 {
                break;
            }
            buff[..length].copy_from_slice(&t_buff[..length]);
            keypos = pos;
        }
        if flag == 0 {
            buff[..length].copy_from_slice(&t_buff[..length]);
        }
        Some(Found {
            flag,
            keypos,
            last_key: pos == end,
        })
    }

    /// `_mi_get_key`: the key at `keypos`. Gives the place behind it.
    pub fn get_key_at(&self, nod_flag: usize, page: &[u8], keypos: usize, key: &mut [u8]) -> Option<usize> {
        let mut pos = if self.is_var_length() { 2 + nod_flag } else { keypos };
        key[0] = 0;
        while pos <= keypos {
            self.get_key(nod_flag, page, &mut pos, key)?;
        }
        Some(pos)
    }

    /// `_mi_get_last_key`, `_mi_get_prev_key`: the key before `endpos`. Gives its place and length; without one the place is the start of the page.
    pub fn get_last_key(&self, nod_flag: usize, page: &[u8], endpos: usize, key: &mut [u8]) -> Option<(usize, usize)> {
        if !self.is_var_length() {
            let length = self.keylength + nod_flag;
            let start = endpos.saturating_sub(length);
            if start > 0 {
                key[..length].copy_from_slice(&page[start..endpos]);
            }
            return Some((start, self.keylength));
        }
        let mut pos = 2 + nod_flag;
        let (mut last, mut length) = (pos, 0);
        key[0] = 0;
        while pos < endpos {
            last = pos;
            length = self.get_key(nod_flag, page, &mut pos, key)?;
        }
        Some((last, length))
    }

    /// `_mi_keylength`: with the pointer to the row.
    pub fn key_length(&self, key: &[u8]) -> usize {
        if !self.is_var_length() {
            return self.keylength;
        }
        self.key_length_part(key, self.keysegs) + self.seg[self.keysegs].length
    }

    /// `_mi_keylength_part`: of the first parts.
    pub fn key_length_part(&self, key: &[u8], parts: usize) -> usize {
        let mut pos = 0;
        for seg in &self.seg[..parts] {
            if seg.flag & HA_NULL_PART != 0 {
                pos += 1;
                if key[pos - 1] == 0 {
                    continue;
                }
            }
            pos += if seg.has_length() {
                get_key_length(key, &mut pos)
            } else {
                seg.length
            };
        }
        pos
    }

    /// `pack_key`: how many bytes the page grows by (or shrinks, if the key behind can now lean on this one) when `key` is stored before
    /// `next_key` and behind `prev_key`.
    pub fn pack_key(
        &self,
        nod_flag: usize,
        next_key: Option<&[u8]>,
        prev_key: Option<&[u8]>,
        key: &[u8],
        s_temp: &mut KeyParam,
    ) -> isize {
        *s_temp = KeyParam::default();
        match self.pack {
            PackKind::Static => s_temp.totlength = self.keylength + nod_flag,
            PackKind::Var => s_temp.totlength = self.key_length(key) + nod_flag,
            PackKind::VarPack => return self.calc_var_pack_key_length(nod_flag, next_key, prev_key, key, s_temp),
            PackKind::BinPack => return self.calc_bin_pack_key_length(nod_flag, next_key, prev_key, key, s_temp),
        }
        s_temp.totlength as isize
    }

    /// `_mi_calc_var_pack_key_length`
    fn calc_var_pack_key_length(
        &self,
        nod_flag: usize,
        mut next_key: Option<&[u8]>,
        mut prev_key: Option<&[u8]>,
        key: &[u8],
        s: &mut KeyParam,
    ) -> isize {
        let seg = &self.seg[0];
        let mut key_length = self.key_length(key) + nod_flag;
        // In a full-text key words count as equal as the collation has it.
        let sort_order = match seg.charset {
            Some(cs) if self.has(HA_FULLTEXT) && seg.is_text() && !cs.use_strnxfrm() => cs.sort_order,
            _ => None,
        };
        let common = |a: &[u8], b: &[u8]| {
            let same = |x: u8, y: u8| x == y || sort_order.is_some_and(|o| o[usize::from(x)] == o[usize::from(y)]);
            a.iter().zip(b).take_while(|(x, y)| same(**x, **y)).count()
        };
        let (diff_flag, pack_marker) = if seg.length >= 127 { (2, 32768) } else { (1, 128) };
        s.pack_marker = pack_marker;
        let mut pos = 0;
        let mut prev_pos = 0;
        if seg.flag & HA_NULL_PART != 0 {
            pos = 1;
            if key[0] == 0 {
                s.key = 1;
                s.totlength = key_length - 1 + diff_flag;
                return s.totlength as isize;
            }
            s.store_not_null = 1;
            key_length -= 1;
            prev_pos = 1;
            prev_key = prev_key.filter(|prev| prev[0] != 0);
        }
        let (new_key_length, length_pack) = get_key_pack_length(key, &mut pos);
        let start = pos;
        let key_end = start + new_key_length;
        let mut org_key_length = 0;
        let mut ref_length = 0;
        if let Some(prev) = prev_key {
            org_key_length = get_key_length(prev, &mut prev_pos);
            let end = start + new_key_length.min(org_key_length);
            ref_length = common(&key[start..end], &prev[prev_pos..prev_pos + org_key_length]);
            s.prev_key = prev_pos + ref_length;
        }
        pos = start + ref_length;
        s.key = pos;
        s.key_length = key_end - pos;
        let mut length;
        if prev_key.is_some() && new_key_length != 0 && new_key_length == org_key_length && pos == key_end {
            // The first part is that of the key before.
            s.ref_length = pack_marker;
            length = (key_length - new_key_length - length_pack + diff_flag) as isize;
            if let Some(next) = next_key.take() {
                s.n_length = next[0].into();
            }
        } else if ref_length > 0 {
            s.ref_length = ref_length + pack_marker;
            length = (key_length - ref_length - length_pack + diff_flag) as isize;
            length += get_pack_length(new_key_length - ref_length) as isize;
        } else {
            s.key_length += s.store_not_null;
            length = (key_length - length_pack + diff_flag) as isize;
        }
        s.totlength = length as usize;
        s.has_next = next_key.is_some();
        // `prev_key` is counted from behind the length of the key before.
        s.prev_key = prev_pos;
        let Some(next) = next_key else {
            return length;
        };
        let packed = next[0] & 128 != 0;
        let mut next_pos = diff_flag;
        let mut n_length = if diff_flag == 2 {
            mi_korr(&next[..2]) as usize & 32767
        } else {
            usize::from(next[0] & 127)
        };
        if !packed {
            n_length -= s.store_not_null;
        }
        if n_length == 0 && !packed {
            return length;
        }
        let new_ref_length = s.ref_length;
        let mut next_length_pack = 0;
        let mut ref_length = 0;
        if packed {
            if n_length == 0 {
                // The key behind had the same first part as the one before.
                if new_ref_length != 0 {
                    s.part_of_prev_key = new_ref_length;
                    s.prev_length = org_key_length - (new_ref_length - pack_marker);
                    s.n_ref_length = s.part_of_prev_key;
                    s.n_length = s.prev_length;
                    s.prev_key += new_ref_length - pack_marker;
                    length += (s.prev_length + get_pack_length(s.prev_length)) as isize;
                } else {
                    s.prev_length = org_key_length;
                    s.n_ref_length = org_key_length;
                    s.n_length = org_key_length;
                    length += org_key_length as isize;
                }
                return length;
            }
            ref_length = n_length;
            (n_length, next_length_pack) = get_key_pack_length(next, &mut next_pos);
            if new_ref_length == 0 {
                s.prev_length = ref_length;
                s.n_length = n_length + ref_length;
                s.n_ref_length = s.n_length;
                return length + ref_length as isize - next_length_pack as isize;
            }
            if ref_length + pack_marker > new_ref_length {
                // It leaned on more of the key before than the new one has.
                let new_pack_length = new_ref_length - pack_marker;
                s.part_of_prev_key = new_ref_length;
                s.prev_length = ref_length - new_pack_length;
                s.n_length = n_length + s.prev_length;
                s.n_ref_length = s.n_length;
                s.prev_key += new_pack_length;
                length -= next_length_pack as isize - get_pack_length(s.n_length) as isize;
                return length + s.prev_length as isize;
            }
        }
        let from = start + ref_length;
        let until = key_end.min(from + n_length).max(from);
        let more = common(&key[from..until], &next[next_pos..]);
        if more == 0 {
            s.has_next = false;
            return length;
        }
        ref_length += more;
        n_length -= more;
        length -= (more + next_length_pack) as isize;
        if n_length == 0 && ref_length == new_key_length {
            s.n_ref_length = pack_marker;
        } else {
            s.n_ref_length = ref_length | pack_marker;
            length += get_pack_length(n_length) as isize;
            s.n_length = n_length;
        }
        length
    }

    /// `_mi_calc_bin_pack_key_length`
    fn calc_bin_pack_key_length(
        &self,
        nod_flag: usize,
        next_key: Option<&[u8]>,
        prev_key: Option<&[u8]>,
        key: &[u8],
        s: &mut KeyParam,
    ) -> isize {
        let key_length = self.key_length(key) + nod_flag;
        s.totlength = key_length;
        let common = |a: &[u8], b: &[u8]| a.iter().zip(b).take_while(|(x, y)| x == y).count();
        let ref_length = prev_key.map_or(0, |prev| common(&key[..key_length], prev));
        s.ref_length = ref_length;
        let length = (key_length - ref_length + get_pack_length(ref_length)) as isize;
        let Some(next) = next_key else {
            return length;
        };
        s.has_next = true;
        let mut next_pos = 0;
        let (next_length, next_length_pack) = get_key_pack_length(next, &mut next_pos);
        let pack = |n: usize| get_pack_length(n) as isize;
        if next_length > ref_length {
            // The key behind has more in common with the one before than with this one.
            s.n_ref_length = ref_length;
            s.prev_length = next_length - ref_length;
            s.prev_key = ref_length;
            return length + s.prev_length as isize - next_length_pack as isize + pack(ref_length);
        }
        let ref_length = next_length + common(&key[next_length..], &next[next_pos..]);
        if ref_length == next_length {
            s.has_next = false;
            return length;
        }
        s.n_ref_length = ref_length;
        length - (ref_length - next_length) as isize - next_length_pack as isize + pack(ref_length)
    }

    /// `store_key`: writes `key` to `to`, where `pack_key` has made room, and changes the head of the key behind it.
    pub fn store_key(&self, to: &mut [u8], key: &[u8], prev_key: Option<&[u8]>, s: &mut KeyParam) {
        match self.pack {
            PackKind::Static | PackKind::Var => to[..s.totlength].copy_from_slice(&key[..s.totlength]),
            PackKind::VarPack => store_var_pack_key(to, key, prev_key, s),
            PackKind::BinPack => {
                let mut end = 0;
                store_key_length(to, &mut end, s.ref_length);
                let rest = &key[s.ref_length..s.totlength];
                to[end..end + rest.len()].copy_from_slice(rest);
                if s.has_next {
                    end += rest.len();
                    store_key_length(to, &mut end, s.n_ref_length);
                    if s.prev_length > 0 {
                        let prev = prev_key.expect("a part of it is stored");
                        to[end..end + s.prev_length].copy_from_slice(&prev[s.prev_key..s.prev_key + s.prev_length]);
                    }
                }
            }
        }
    }
}

/// `_mi_store_var_pack_key`
fn store_var_pack_key(to: &mut [u8], key: &[u8], prev_key: Option<&[u8]>, s: &mut KeyParam) {
    let bytes = if s.pack_marker == 128 { 1 } else { 2 };
    // `store_pack_length`
    let put = |to: &mut [u8], end: &mut usize, length: usize| {
        mi_store(&mut to[*end..*end + bytes], length as u64);
        *end += bytes;
    };
    let mut end = 0;
    if s.ref_length != 0 {
        put(to, &mut end, s.ref_length);
        if s.ref_length != s.pack_marker {
            store_key_length(to, &mut end, s.key_length);
        }
    } else {
        put(to, &mut end, s.key_length);
    }
    let length = s.totlength - end;
    to[end..end + length].copy_from_slice(&key[s.key..s.key + length]);
    if !s.has_next {
        return;
    }
    end += length;
    if s.prev_length != 0 {
        if s.part_of_prev_key != 0 {
            put(to, &mut end, s.part_of_prev_key);
            store_key_length(to, &mut end, s.n_length);
        } else {
            s.n_length += s.store_not_null;
            put(to, &mut end, s.n_length);
        }
        let prev = prev_key.expect("a part of it is stored");
        to[end..end + s.prev_length].copy_from_slice(&prev[s.prev_key..s.prev_key + s.prev_length]);
    } else if s.n_ref_length != 0 {
        put(to, &mut end, s.n_ref_length);
        if s.n_ref_length != s.pack_marker {
            store_key_length(to, &mut end, s.n_length);
        }
    } else {
        s.n_length += s.store_not_null;
        put(to, &mut end, s.n_length);
    }
}

impl MiInfo {
    /// `_mi_check_index`
    pub fn check_index(&mut self, s: &MyisamShare, inx: u32) -> HaResult<usize> {
        let keynr = inx as usize;
        if keynr >= s.base.keys || !s.is_key_active(keynr) {
            let is_empty = s.state.state.records.get() == 0;
            return Err(if is_empty {
                HaError::END_OF_FILE
            } else {
                HaError::WRONG_INDEX
            });
        }
        if self.lastinx != inx as i32 {
            self.lastinx = inx as i32;
            self.page_changed = true;
            self.update &= HA_STATE_CHANGED | HA_STATE_ROW_CHANGED;
            self.update |= HA_STATE_NEXT_FOUND | HA_STATE_PREV_FOUND;
        }
        Ok(keynr)
    }

    /// The end of a search that failed.
    #[cold]
    fn lost(&mut self, error: HaError) -> HaError {
        self.lastpos = HA_OFFSET_ERROR;
        self.page_changed = true;
        error
    }

    /// `_mi_search`: `Ok(true)`: `lastkey` and `lastpos` are what was looked for; `Ok(false)`: it is in a page further up, and at the top there is none.
    pub fn search(
        &mut self,
        s: &MyisamShare,
        keyinfo: &MiKeydef,
        key: &[u8],
        key_len: usize,
        nextflag: u32,
        pos: u64,
    ) -> HaResult<bool> {
        if pos == HA_OFFSET_ERROR {
            self.lastpos = HA_OFFSET_ERROR;
            if nextflag & (SEARCH_SMALLER | SEARCH_BIGGER | SEARCH_LAST) == 0 {
                return Err(HaError::KEY_NOT_FOUND);
            }
            return Ok(false);
        }
        self.fetch_own_keypage(s, keyinfo, pos).map_err(|e| self.lost(e))?;
        let mut lastkey: KeyBuff = [0; MI_MAX_KEY_BUFF];
        let nod_flag = s.test_if_nod(&self.buff);
        let found = keyinfo.bin_search(nod_flag, &self.buff, key, key_len, nextflag, &mut lastkey);
        let Found { flag, mut keypos, .. } = found.ok_or_else(|| self.crashed())?;
        let maxpos = mi_getint(&self.buff) - 1;
        let down = kpos(nod_flag, &self.buff, keypos);
        if flag != 0 {
            if self.search(s, keyinfo, key, key_len, nextflag, down)? {
                return Ok(true);
            }
            if flag > 0 {
                if nextflag & (SEARCH_SMALLER | SEARCH_LAST) != 0 && keypos == 2 + nod_flag {
                    return Ok(false);
                }
            } else if nextflag & SEARCH_BIGGER != 0 && keypos >= maxpos {
                return Ok(false);
            }
        } else if nextflag & SEARCH_FIND != 0
            && nod_flag != 0
            && (keyinfo.flag() & (HA_NOSAME | u32::from(HA_NULL_PART)) != HA_NOSAME || key_len != USE_WHOLE_KEY)
        {
            // There may be more of them before this one.
            match self.search(s, keyinfo, key, key_len, SEARCH_FIND, down) {
                Err(HaError::KEY_NOT_FOUND) => self.last_keypage = HA_OFFSET_ERROR,
                found => return found,
            }
        }
        if pos != self.last_keypage {
            self.fetch_own_keypage(s, keyinfo, pos).map_err(|e| self.lost(e))?;
        }
        if nextflag & (SEARCH_SMALLER | SEARCH_LAST) != 0 && flag != 0 {
            let last = keyinfo.get_last_key(nod_flag, &self.buff, keypos, &mut self.lastkey);
            let Some((_, length)) = last else {
                let error = self.crashed();
                return Err(self.lost(error));
            };
            self.lastkey_length = length;
            if nextflag & SEARCH_SMALLER == 0 && ha_key_cmp(&keyinfo.seg, &self.lastkey, key, key_len, SEARCH_FIND) != 0
            {
                return Err(self.lost(HaError::KEY_NOT_FOUND));
            }
        } else {
            let Some(length) = keyinfo.get_key(nod_flag, &self.buff, &mut keypos, &mut lastkey) else {
                let error = self.crashed();
                return Err(self.lost(error));
            };
            self.lastkey_length = length;
            self.lastkey[..length].copy_from_slice(&lastkey[..length]);
        }
        self.lastpos = s.dpos(&self.lastkey, self.lastkey_length);
        self.int_keypos = keypos;
        self.int_maxpos = maxpos;
        self.stands_at(keyinfo, nod_flag);
        Ok(true)
    }

    /// The next search may go on in the page that is in `buff`.
    fn stands_at(&mut self, keyinfo: &MiKeydef, nod_flag: usize) {
        self.int_nod_flag = nod_flag;
        self.int_keytree_version = keyinfo.version.get();
        self.last_search_keypage = self.last_keypage;
        self.page_changed = false;
        self.buff_used = false;
    }

    /// `_mi_search` for `lastkey` itself, which stays if nothing is found.
    pub fn search_from_last(&mut self, s: &MyisamShare, keyinfo: &MiKeydef, nextflag: u32, pos: u64) -> HaResult<bool> {
        let other = std::mem::take(&mut self.search_key);
        let key = std::mem::replace(&mut self.lastkey, other);
        let length = self.lastkey_length;
        let found = self.search(s, keyinfo, &key, USE_WHOLE_KEY, nextflag, pos);
        self.search_key = if found == Ok(true) {
            key
        } else {
            self.lastkey_length = length;
            std::mem::replace(&mut self.lastkey, key)
        };
        found
    }

    /// `_mi_search_next`: the key behind `lastkey`, or before it. `Ok(false)`: there is none.
    pub fn search_next(&mut self, s: &MyisamShare, keyinfo: &MiKeydef, nextflag: u32, pos: u64) -> HaResult<bool> {
        let bigger = nextflag & SEARCH_BIGGER != 0;
        if (bigger && self.int_keypos >= self.int_maxpos)
            || self.page_changed
            || (self.int_keytree_version != keyinfo.version.get() && (self.int_nod_flag != 0 || self.buff_used))
        {
            return self.search_from_last(s, keyinfo, nextflag, pos);
        }
        if self.buff_used {
            self.fetch_own_keypage(s, keyinfo, self.last_search_keypage)?;
            self.buff_used = false;
        }
        let nod_flag = s.test_if_nod(&self.buff);
        if bigger {
            let down = kpos(nod_flag, &self.buff, self.int_keypos);
            if down != HA_OFFSET_ERROR && self.search_from_last(s, keyinfo, nextflag, down)? {
                return Ok(true);
            }
            // The way down may have taken the page away; then `search` has not found anything, and the page is read again.
            if nod_flag != 0 && self.last_keypage != self.last_search_keypage {
                self.fetch_own_keypage(s, keyinfo, self.last_search_keypage)?;
                self.buff_used = false;
            }
            let length = keyinfo.get_key(nod_flag, &self.buff, &mut self.int_keypos, &mut self.lastkey);
            self.lastkey_length = length.ok_or_else(|| self.crashed())?;
        } else {
            let mut lastkey: KeyBuff = [0; MI_MAX_KEY_BUFF];
            let last = keyinfo.get_last_key(nod_flag, &self.buff, self.int_keypos, &mut lastkey);
            (self.int_keypos, _) = last.ok_or_else(|| self.crashed())?;
            if self.int_keypos == 2 {
                return self.search_from_last(s, keyinfo, nextflag, pos);
            }
            let down = kpos(nod_flag, &self.buff, self.int_keypos);
            let keypos = self.int_keypos;
            if self.search_from_last(s, keyinfo, nextflag, down)? {
                return Ok(true);
            }
            if nod_flag != 0 && self.last_keypage != self.last_search_keypage {
                self.fetch_own_keypage(s, keyinfo, self.last_search_keypage)?;
                self.buff_used = false;
            }
            let last = keyinfo.get_last_key(nod_flag, &self.buff, keypos, &mut self.lastkey);
            (_, self.lastkey_length) = last.ok_or_else(|| self.crashed())?;
        }
        self.lastpos = s.dpos(&self.lastkey, self.lastkey_length);
        Ok(true)
    }

    /// `_mi_search_first`
    pub fn search_first(&mut self, s: &MyisamShare, keyinfo: &MiKeydef, mut pos: u64) -> HaResult<bool> {
        self.lastpos = HA_OFFSET_ERROR;
        if pos == HA_OFFSET_ERROR {
            return Err(HaError::KEY_NOT_FOUND);
        }
        let mut nod_flag = 0;
        while pos != HA_OFFSET_ERROR {
            self.fetch_own_keypage(s, keyinfo, pos)?;
            nod_flag = s.test_if_nod(&self.buff);
            pos = kpos(nod_flag, &self.buff, 2 + nod_flag);
        }
        let mut keypos = 2 + nod_flag;
        self.lastkey[0] = 0;
        let length = keyinfo.get_key(nod_flag, &self.buff, &mut keypos, &mut self.lastkey);
        self.lastkey_length = length.ok_or_else(|| self.crashed())?;
        self.int_keypos = keypos;
        self.int_maxpos = mi_getint(&self.buff) - 1;
        self.stands_at(keyinfo, nod_flag);
        self.lastpos = s.dpos(&self.lastkey, self.lastkey_length);
        Ok(true)
    }

    /// `_mi_search_last`
    pub fn search_last(&mut self, s: &MyisamShare, keyinfo: &MiKeydef, mut pos: u64) -> HaResult<bool> {
        self.lastpos = HA_OFFSET_ERROR;
        if pos == HA_OFFSET_ERROR {
            return Err(HaError::KEY_NOT_FOUND);
        }
        let (mut nod_flag, mut end) = (0, 0);
        while pos != HA_OFFSET_ERROR {
            self.fetch_own_keypage(s, keyinfo, pos)?;
            end = mi_getint(&self.buff);
            nod_flag = s.test_if_nod(&self.buff);
            pos = kpos(nod_flag, &self.buff, end);
        }
        let last = keyinfo.get_last_key(nod_flag, &self.buff, end, &mut self.lastkey);
        (_, self.lastkey_length) = last.ok_or_else(|| self.crashed())?;
        self.lastpos = s.dpos(&self.lastkey, self.lastkey_length);
        (self.int_keypos, self.int_maxpos) = (end, end);
        self.stands_at(keyinfo, nod_flag);
        Ok(true)
    }
}
