// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/myisam/mi_delete.cc, storage/myisam/mi_delete_all.cc.

//! Deleting the last row read, and taking a key out of a tree: a page that gets too empty joins the one beside it.

use crate::mf_keycache::FlushType;
use crate::mi_search::{Found, KeyParam, kpos};
use crate::mi_write::{Upward, find_half_pos, ft_sint_korr, is_last_index, shift};
use crate::myisamdef::*;
use errors::HaError;
use handler::*;

/// What a page tells the one above after a key has gone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Deleted {
    Done,
    /// The page has too few keys now.
    Underflow,
    /// It was split, and `key` is to be put into the page above.
    Insert,
}

impl MiInfo {
    /// `mi_delete`
    pub fn mi_delete(&mut self, record: &Record) -> HaResult<()> {
        self.sync_status();
        let s = self.s.clone();
        if self.update & HA_STATE_AKTIV == 0 {
            return Err(HaError::KEY_NOT_FOUND);
        }
        if s.options & HA_OPTION_READ_ONLY_DATA != 0 {
            return Err(HaError(libc::EACCES));
        }
        self.readinfo_for_write(&s)?;
        if s.has_checksum {
            self.checksum = s.calc_checksum(record);
        }
        let mut old_key = std::mem::take(&mut self.lastkey2);
        let deleted = self.delete_keys_and_row(&s, &mut old_key, record);
        self.lastkey2 = old_key;
        if let Err(e) = deleted {
            if e != HaError::RECORD_CHANGED {
                self.crashed_now(("mi_delete.cc", 152));
            }
            self.writeinfo(&s);
            self.update |= HA_STATE_WRITTEN;
            return Err(if e == HaError::KEY_NOT_FOUND { self.crashed() } else { e });
        }
        if s.has_checksum {
            self.state.checksum.add(self.checksum.wrapping_neg());
        }
        self.update = HA_STATE_CHANGED | HA_STATE_DELETED | HA_STATE_ROW_CHANGED;
        self.state.records.sub(1);
        self.writeinfo(&s);
        Ok(())
    }

    fn delete_keys_and_row(&mut self, s: &MyisamShare, old_key: &mut [u8], record: &Record) -> HaResult<()> {
        self.compare_record(s, record)?;
        self.mark_file_changed(s)?;
        for (i, keyinfo) in s.keyinfo.iter().enumerate() {
            if !s.is_key_active(i) {
                continue;
            }
            keyinfo.version.add(1);
            if keyinfo.has(HA_FULLTEXT) {
                self.ft_del(s, i, old_key, record, self.lastpos)?;
            } else {
                let length = s.make_key(keyinfo, old_key, record, self.lastpos);
                self.ck_delete(s, i, old_key, length)?;
            }
        }
        if s.options & HA_OPTION_PACK_RECORD != 0 {
            self.delete_dynamic_record(s, self.lastpos, false)
        } else {
            self.delete_static_record(s)
        }
    }

    /// `ck_delete`: `_mi_ck_delete`, or that of an R-tree.
    pub fn ck_delete(&mut self, s: &MyisamShare, keynr: usize, key: &mut [u8], key_length: usize) -> HaResult<()> {
        let keyinfo = &s.keyinfo[keynr];
        if keyinfo.key_alg == HA_KEY_ALG_RTREE {
            return self.rtree_delete(s, keynr, key, key_length);
        }
        let root = &s.state.key_root[keynr];
        let mut new_root = root.get();
        let deleted = self.ck_real_delete(s, keyinfo, key, key_length, &mut new_root);
        root.set(new_root);
        deleted
    }

    /// `_mi_ck_real_delete`
    pub fn ck_real_delete(
        &mut self,
        s: &MyisamShare,
        keyinfo: &MiKeydef,
        key: &mut [u8],
        key_length: usize,
        root: &mut u64,
    ) -> HaResult<()> {
        let old_root = *root;
        if old_root == HA_OFFSET_ERROR {
            return Err(self.crashed());
        }
        let mut root_buff = self.take_page_buff(keyinfo);
        self.fetch_keypage(s, keyinfo, old_root, &mut root_buff)?;
        let comp_flag = if keyinfo.has(HA_FULLTEXT) {
            SEARCH_FIND | SEARCH_UPDATE
        } else {
            SEARCH_SAME
        };
        match self.d_search(s, keyinfo, comp_flag, key, key_length, old_root, &mut root_buff)? {
            Deleted::Done => {}
            Deleted::Insert => self.enlarge_root(s, keyinfo, key, root)?,
            Deleted::Underflow => {
                let nod_flag = s.test_if_nod(&root_buff);
                if mi_getint(&root_buff) <= nod_flag + 3 {
                    // No key is left in it.
                    *root = kpos(nod_flag, &root_buff, 2 + nod_flag);
                    self.dispose(s, keyinfo, old_root)?;
                } else {
                    self.write_keypage(s, keyinfo, old_root, &root_buff)?;
                }
            }
        }
        self.page_buffs.push(root_buff);
        Ok(())
    }

    /// `d_search`: looks for the key from the page `anc_buff` down and takes it out.
    #[allow(clippy::too_many_arguments)]
    fn d_search(
        &mut self,
        s: &MyisamShare,
        keyinfo: &MiKeydef,
        mut comp_flag: u32,
        key: &mut [u8],
        key_length: usize,
        page: u64,
        anc_buff: &mut [u8],
    ) -> HaResult<Deleted> {
        let search_key_length = if comp_flag & SEARCH_FIND != 0 {
            key_length
        } else {
            USE_WHOLE_KEY
        };
        let mut lastkey: KeyBuff = [0; MI_MAX_KEY_BUFF];
        let nod_flag = s.test_if_nod(anc_buff);
        let found = keyinfo.bin_search(nod_flag, anc_buff, key, search_key_length, comp_flag, &mut lastkey);
        let mut found = found.ok_or_else(|| self.crashed())?;
        if found.flag == 0 && keyinfo.has(HA_FULLTEXT) {
            let mut off = 0;
            off += get_key_length(&lastkey, &mut off);
            let mut subkeys = ft_sint_korr(&lastkey[off..]);
            comp_flag = SEARCH_SAME;
            if subkeys >= 0 {
                if let Some(rows) = &mut self.ft1_to_ft2 {
                    rows.extend_from_slice(&lastkey[off..off + s.ft2_keyinfo.keylength]);
                } else {
                    let again = keyinfo.bin_search(nod_flag, anc_buff, key, USE_WHOLE_KEY, comp_flag, &mut lastkey);
                    found = again.ok_or_else(|| self.crashed())?;
                }
            } else {
                // The rows of the word have a tree of their own.
                let mut pos = found.keypos;
                let length = keyinfo.get_key(nod_flag, anc_buff, &mut pos, &mut lastkey);
                let length = length.ok_or_else(|| self.crashed())?;
                let mut root = s.dpos(&lastkey, length);
                if subkeys == -1 {
                    // This was the last but one: the page of the tree goes, and the word with it.
                    self.dispose(s, keyinfo, root)?;
                } else {
                    let ft2 = &s.ft2_keyinfo;
                    pos -= ft2.keylength + nod_flag;
                    let mut off = 0;
                    off += get_key_length(key, &mut off);
                    let deleted = self.ck_real_delete(s, ft2, &mut key[off..], HA_FT_WLEN, &mut root);
                    let place = &mut anc_buff[pos..pos + ft2.keylength];
                    s.dpointer(&mut place[HA_FT_WLEN..], root);
                    subkeys += 1;
                    place[..HA_FT_WLEN].copy_from_slice(&subkeys.to_be_bytes());
                    deleted?;
                    self.write_keypage(s, keyinfo, page, anc_buff)?;
                    return Ok(Deleted::Done);
                }
            }
        }
        let Found { flag, keypos, .. } = found;
        let mut leaf = None;
        let leaf_page = kpos(nod_flag, anc_buff, keypos);
        if nod_flag != 0 {
            let mut buff = self.take_page_buff(keyinfo);
            self.fetch_keypage(s, keyinfo, leaf_page, &mut buff)?;
            leaf = Some(buff);
        }
        let mut save = flag == 0;
        let mut result = if flag != 0 {
            let Some(leaf_buff) = leaf.as_mut() else {
                return Err(self.crashed());
            };
            self.d_search(s, keyinfo, comp_flag, key, key_length, leaf_page, leaf_buff)?
        } else {
            let length = mi_getint(anc_buff);
            let removed = remove_key(keyinfo, nod_flag, keypos, &mut lastkey, anc_buff, length);
            let (removed, next_block) = removed.ok_or_else(|| self.crashed())?;
            let length = length - removed;
            mi_putint(anc_buff, length, nod_flag);
            let Some(leaf_buff) = leaf.as_mut() else {
                self.write_keypage(s, keyinfo, page, anc_buff)?;
                let few = length <= self.min_length(keyinfo);
                return Ok(if few { Deleted::Underflow } else { Deleted::Done });
            };
            self.del(
                s,
                keyinfo,
                key,
                anc_buff,
                leaf_page,
                leaf_buff,
                keypos,
                next_block,
                &mut lastkey,
            )?
        };
        match result {
            Deleted::Done => {}
            Deleted::Underflow => {
                save = true;
                let leaf_buff = leaf.as_mut().expect("it has a page below");
                let few = self.underflow(s, keyinfo, anc_buff, leaf_page, leaf_buff, keypos)?;
                result = if few { Deleted::Underflow } else { Deleted::Done };
            }
            Deleted::Insert => {
                save = true;
                let last = keyinfo.get_last_key(nod_flag, anc_buff, keypos, &mut lastkey);
                last.ok_or_else(|| self.crashed())?;
                let inserted = self.insert_key(s, keyinfo, key, anc_buff, keypos, &mut lastkey, None, false)?;
                result = if inserted == Upward::Insert {
                    Deleted::Insert
                } else {
                    Deleted::Done
                };
            }
        }
        if result == Deleted::Done && mi_getint(anc_buff) > keyinfo.block_length {
            save = true;
            self.split_page(s, keyinfo, key, anc_buff, &mut lastkey, false)?;
            result = Deleted::Insert;
        }
        if save && result != Deleted::Underflow {
            self.write_keypage(s, keyinfo, page, anc_buff)?;
        }
        self.page_buffs.extend(leaf);
        Ok(result)
    }

    /// A page with no more bytes than this joins another.
    fn min_length(&self, keyinfo: &MiKeydef) -> usize {
        if self.quick_mode {
            MI_MIN_KEYBLOCK_LENGTH
        } else {
            keyinfo.underflow_block_length
        }
    }

    /// `del`: the key that goes stands in a page above others; the last key of the leaves before it takes its place.
    #[allow(clippy::too_many_arguments)]
    fn del(
        &mut self,
        s: &MyisamShare,
        keyinfo: &MiKeydef,
        key: &mut [u8],
        anc_buff: &mut [u8],
        leaf_page: u64,
        leaf_buff: &mut [u8],
        mut keypos: usize,
        next_block: u64,
        ret_key: &mut [u8],
    ) -> HaResult<Deleted> {
        let mut keybuff: KeyBuff = [0; MI_MAX_KEY_BUFF];
        let nod_flag = s.test_if_nod(leaf_buff);
        let mut endpos = mi_getint(leaf_buff);
        let last = keyinfo.get_last_key(nod_flag, leaf_buff, endpos, &mut keybuff);
        let (key_start, _) = last.ok_or_else(|| self.crashed())?;
        if nod_flag != 0 {
            let next_page = kpos(nod_flag, leaf_buff, endpos);
            let mut next_buff = self.take_page_buff(keyinfo);
            self.fetch_keypage(s, keyinfo, next_page, &mut next_buff)?;
            let mut result = self.del(
                s,
                keyinfo,
                key,
                anc_buff,
                next_page,
                &mut next_buff,
                keypos,
                next_block,
                ret_key,
            )?;
            if result != Deleted::Done {
                endpos = mi_getint(leaf_buff);
                if result == Deleted::Underflow {
                    let few = self.underflow(s, keyinfo, leaf_buff, next_page, &mut next_buff, endpos)?;
                    result = if few { Deleted::Underflow } else { Deleted::Done };
                    if !few && mi_getint(leaf_buff) > keyinfo.block_length {
                        self.split_page(s, keyinfo, key, leaf_buff, ret_key, false)?;
                        result = Deleted::Insert;
                    }
                } else {
                    let last = keyinfo.get_last_key(nod_flag, leaf_buff, endpos, &mut keybuff);
                    last.ok_or_else(|| self.crashed())?;
                    let inserted = self.insert_key(s, keyinfo, key, leaf_buff, endpos, &mut keybuff, None, false)?;
                    result = if inserted == Upward::Insert {
                        Deleted::Insert
                    } else {
                        Deleted::Done
                    };
                }
                self.write_keypage(s, keyinfo, leaf_page, leaf_buff)?;
            }
            self.page_buffs.push(next_buff);
            return Ok(result);
        }
        mi_putint(leaf_buff, key_start, nod_flag);
        self.write_keypage(s, keyinfo, leaf_page, leaf_buff)?;
        let reflength = s.base.key_reflength;
        let a_length = mi_getint(anc_buff);
        let is_first = keypos == 2 + reflength;
        if !is_first {
            let last = keyinfo.get_last_key(reflength, anc_buff, keypos, ret_key);
            last.ok_or_else(|| self.crashed())?;
        }
        let length = replace_key(
            keyinfo,
            reflength,
            anc_buff,
            keypos,
            a_length,
            (!is_first).then_some(&*ret_key),
            &keybuff,
        );
        let taken = keyinfo.get_key(reflength, anc_buff, &mut keypos, ret_key);
        taken.ok_or_else(|| self.crashed())?;
        s.kpointer(&mut anc_buff[keypos - reflength..], next_block);
        mi_putint(anc_buff, length, reflength);
        let few = mi_getint(leaf_buff) <= self.min_length(keyinfo);
        Ok(if few { Deleted::Underflow } else { Deleted::Done })
    }

    /// `underflow`: the page `leaf_buff` joins the one beside it, or the two share their keys. Says whether `anc_buff` has too few keys then.
    fn underflow(
        &mut self,
        s: &MyisamShare,
        keyinfo: &MiKeydef,
        anc_buff: &mut [u8],
        leaf_page: u64,
        leaf_buff: &mut [u8],
        keypos: usize,
    ) -> HaResult<bool> {
        let mut buff = std::mem::take(&mut self.buff);
        self.buff_used = true;
        if is_last_index(s, keyinfo, self.lastinx) {
            self.page_changed = true;
        }
        let anc_length = mi_getint(anc_buff);
        let first = 2 + s.base.key_reflength;
        let right = (keypos < anc_length && self.state.records.get() & 1 != 0) || keypos == first;
        let result = if right {
            self.join_next(s, keyinfo, anc_buff, leaf_page, leaf_buff, keypos, &mut buff)
        } else {
            self.join_prev(s, keyinfo, anc_buff, leaf_page, leaf_buff, keypos, &mut buff)
        };
        self.buff = buff;
        result
    }

    /// The first half of `underflow`: with the page behind.
    #[allow(clippy::too_many_arguments)]
    fn join_next(
        &mut self,
        s: &MyisamShare,
        keyinfo: &MiKeydef,
        anc_buff: &mut [u8],
        leaf_page: u64,
        leaf_buff: &mut [u8],
        keypos: usize,
        buff: &mut [u8],
    ) -> HaResult<bool> {
        let reflength = s.base.key_reflength;
        let first = 2 + reflength;
        let nod_flag = s.test_if_nod(leaf_buff);
        let p_length = nod_flag + 2;
        let mut anc_length = mi_getint(anc_buff);
        let leaf_length = mi_getint(leaf_buff);
        let mut anc_key: KeyBuff = [0; MI_MAX_KEY_BUFF];
        let mut leaf_key: KeyBuff = [0; MI_MAX_KEY_BUFF];
        let mut next_keypos = keypos;
        let key_behind = if keyinfo.pack == PackKind::BinPack {
            keyinfo.get_key_at(reflength, anc_buff, keypos, buff)
        } else {
            buff[..3].fill(0);
            keyinfo
                .get_key(reflength, anc_buff, &mut next_keypos, buff)
                .map(|_| next_keypos)
        };
        next_keypos = key_behind.ok_or_else(|| self.crashed())?;
        let next_page = kpos(reflength, anc_buff, next_keypos);
        self.fetch_keypage(s, keyinfo, next_page, buff)?;
        let mut buff_length = mi_getint(buff);
        // The pointer before the keys of the page behind, and the key between the two.
        anc_buff[next_keypos - reflength..next_keypos].copy_from_slice(&buff[2..2 + reflength]);
        let between = keyinfo.get_last_key(reflength, anc_buff, next_keypos, &mut anc_key);
        between.ok_or_else(|| self.crashed())?;
        let last = keyinfo.get_last_key(nod_flag, leaf_buff, leaf_length, &mut leaf_key);
        last.ok_or_else(|| self.crashed())?;
        let prev_key = (leaf_length != p_length).then_some(&leaf_key[..]);
        let mut s_temp = KeyParam::default();
        let t_length = keyinfo.pack_key(nod_flag, Some(&buff[p_length..]), prev_key, &anc_key, &mut s_temp);
        let length = buff_length - p_length;
        let endpos = ((length + leaf_length) as isize + t_length) as usize;
        buff.copy_within(p_length..buff_length, endpos - length);
        buff[..leaf_length].copy_from_slice(&leaf_buff[..leaf_length]);
        keyinfo.store_key(&mut buff[leaf_length..], &anc_key, prev_key, &mut s_temp);
        buff_length = endpos;
        mi_putint(buff, buff_length, nod_flag);
        let removed = remove_key(keyinfo, reflength, keypos, &mut anc_key, anc_buff, anc_length);
        anc_length -= removed.ok_or_else(|| self.crashed())?.0;
        mi_putint(anc_buff, anc_length, reflength);
        if buff_length <= keyinfo.block_length {
            leaf_buff[..buff_length].copy_from_slice(&buff[..buff_length]);
            self.dispose(s, keyinfo, next_page)?;
        } else {
            let is_first = keypos == first;
            if !is_first {
                let last = keyinfo.get_last_key(reflength, anc_buff, keypos, &mut anc_key);
                last.ok_or_else(|| self.crashed())?;
            }
            let half = find_half_pos(nod_flag, keyinfo, buff, &mut leaf_key);
            let (length, key_length, mut half_pos) = half.ok_or_else(|| self.crashed())?;
            leaf_buff[..length].copy_from_slice(&buff[..length]);
            mi_putint(leaf_buff, length, nod_flag);
            s.kpointer(&mut leaf_key[key_length..], next_page);
            let prev_key = (!is_first).then_some(&anc_key[..]);
            anc_length = replace_key(keyinfo, reflength, anc_buff, keypos, anc_length, prev_key, &leaf_key);
            mi_putint(anc_buff, anc_length, reflength);
            buff.copy_within(half_pos - nod_flag..half_pos, 2);
            let length = keyinfo.get_key(nod_flag, buff, &mut half_pos, &mut leaf_key);
            length.ok_or_else(|| self.crashed())?;
            let t_length = keyinfo.pack_key(nod_flag, None, None, &leaf_key, &mut s_temp) as usize;
            let length = buff_length - half_pos;
            buff.copy_within(half_pos..half_pos + length, p_length + t_length);
            keyinfo.store_key(&mut buff[p_length..], &leaf_key, None, &mut s_temp);
            mi_putint(buff, length + t_length + p_length, nod_flag);
            self.write_keypage(s, keyinfo, next_page, buff)?;
        }
        self.write_keypage(s, keyinfo, leaf_page, leaf_buff)?;
        Ok(anc_length
            <= if self.quick_mode {
                20
            } else {
                keyinfo.underflow_block_length
            })
    }

    /// The second half of `underflow`: with the page before.
    #[allow(clippy::too_many_arguments)]
    fn join_prev(
        &mut self,
        s: &MyisamShare,
        keyinfo: &MiKeydef,
        anc_buff: &mut [u8],
        leaf_page: u64,
        leaf_buff: &mut [u8],
        keypos: usize,
        buff: &mut [u8],
    ) -> HaResult<bool> {
        let reflength = s.base.key_reflength;
        let first = 2 + reflength;
        let nod_flag = s.test_if_nod(leaf_buff);
        let p_length = nod_flag + 2;
        let mut anc_length = mi_getint(anc_buff);
        let leaf_length = mi_getint(leaf_buff);
        let mut anc_key: KeyBuff = [0; MI_MAX_KEY_BUFF];
        let mut leaf_key: KeyBuff = [0; MI_MAX_KEY_BUFF];
        let behind = keypos;
        let last = keyinfo.get_last_key(reflength, anc_buff, keypos, &mut anc_key);
        let (keypos, _) = last.ok_or_else(|| self.crashed())?;
        let next_page = kpos(reflength, anc_buff, keypos);
        self.fetch_keypage(s, keyinfo, next_page, buff)?;
        let mut buff_length = mi_getint(buff);
        let endpos = buff_length;
        anc_buff[behind - reflength..behind].copy_from_slice(&leaf_buff[2..2 + reflength]);
        let mut next_keypos = keypos;
        let between = keyinfo.get_key(reflength, anc_buff, &mut next_keypos, &mut anc_key);
        between.ok_or_else(|| self.crashed())?;
        let last = keyinfo.get_last_key(nod_flag, buff, endpos, &mut leaf_key);
        last.ok_or_else(|| self.crashed())?;
        let has_keys = leaf_length != p_length;
        let prev_key = has_keys.then_some(&leaf_key[..]);
        let mut s_temp = KeyParam::default();
        let next_key = has_keys.then(|| &leaf_buff[p_length..]);
        let t_length = keyinfo.pack_key(nod_flag, next_key, prev_key, &anc_key, &mut s_temp);
        let (from, to) = if t_length >= 0 {
            (p_length, endpos + t_length as usize)
        } else {
            (p_length + t_length.unsigned_abs(), endpos)
        };
        buff[to..to + leaf_length - from].copy_from_slice(&leaf_buff[from..leaf_length]);
        keyinfo.store_key(&mut buff[endpos..], &anc_key, prev_key, &mut s_temp);
        buff_length = ((buff_length + leaf_length - p_length) as isize + t_length) as usize;
        mi_putint(buff, buff_length, nod_flag);
        let removed = remove_key(keyinfo, reflength, keypos, &mut anc_key, anc_buff, anc_length);
        anc_length -= removed.ok_or_else(|| self.crashed())?.0;
        mi_putint(anc_buff, anc_length, reflength);
        if buff_length <= keyinfo.block_length {
            self.dispose(s, keyinfo, leaf_page)?;
        } else {
            let is_first = keypos == first;
            if !is_first {
                let last = keyinfo.get_last_key(reflength, anc_buff, keypos, &mut anc_key);
                last.ok_or_else(|| self.crashed())?;
            }
            let half = find_half_pos(nod_flag, keyinfo, buff, &mut leaf_key);
            let (endpos, key_length, mut half_pos) = half.ok_or_else(|| self.crashed())?;
            s.kpointer(&mut leaf_key[key_length..], leaf_page);
            let prev_key = (!is_first).then_some(&anc_key[..]);
            anc_length = replace_key(keyinfo, reflength, anc_buff, keypos, anc_length, prev_key, &leaf_key);
            mi_putint(anc_buff, anc_length, reflength);
            leaf_buff[2..2 + nod_flag].copy_from_slice(&buff[half_pos - nod_flag..half_pos]);
            let length = keyinfo.get_key(nod_flag, buff, &mut half_pos, &mut leaf_key);
            length.ok_or_else(|| self.crashed())?;
            let t_length = keyinfo.pack_key(nod_flag, None, None, &leaf_key, &mut s_temp) as usize;
            let length = buff_length - half_pos;
            leaf_buff[p_length + t_length..][..length].copy_from_slice(&buff[half_pos..half_pos + length]);
            keyinfo.store_key(&mut leaf_buff[p_length..], &leaf_key, None, &mut s_temp);
            mi_putint(leaf_buff, length + t_length + p_length, nod_flag);
            self.write_keypage(s, keyinfo, leaf_page, leaf_buff)?;
            mi_putint(buff, endpos, nod_flag);
        }
        self.write_keypage(s, keyinfo, next_page, buff)?;
        Ok(anc_length <= keyinfo.block_length / 2)
    }

    /// `mi_delete_all_rows`
    pub fn mi_delete_all_rows(&mut self) -> HaResult<()> {
        self.sync_status();
        let s = self.s.clone();
        if s.options & HA_OPTION_READ_ONLY_DATA != 0 {
            return Err(HaError(libc::EACCES));
        }
        self.readinfo_for_write(&s)?;
        let emptied = self.mark_file_changed(&s).and_then(|()| {
            let (state, info) = (&s.state, &self.state);
            for n in [
                &info.records,
                &info.del,
                &state.split,
                &info.data_file_length,
                &info.empty,
                &info.key_empty,
            ] {
                n.set(0);
            }
            state.dellink.set(HA_OFFSET_ERROR);
            state.sortkey.set(0xffff);
            info.key_file_length.set(s.base.keystart);
            info.checksum.set(0);
            state
                .key_del
                .iter()
                .chain(&state.key_root)
                .for_each(|n| n.set(HA_OFFSET_ERROR));
            let kfile = s.kfile.read();
            let _ = s.key_cache.read().flush_key_blocks(&kfile, FlushType::IgnoreChanged);
            self.dfile.set_len(0).map_err(io_error)?;
            kfile.file.set_len(s.base.keystart).map_err(io_error)
        });
        self.writeinfo(&s);
        if emptied.is_err() {
            self.update |= HA_STATE_WRITTEN;
        }
        emptied
    }
}

/// Puts `key` into a page of `end` bytes at `keypos`, between `prev_key` and the key there. Gives the new length.
fn replace_key(
    keyinfo: &MiKeydef,
    nod_flag: usize,
    page: &mut [u8],
    keypos: usize,
    end: usize,
    prev_key: Option<&[u8]>,
    key: &[u8],
) -> usize {
    let mut s_temp = KeyParam::default();
    let next_key = (keypos != end).then(|| &page[keypos..]);
    let length = keyinfo.pack_key(nod_flag, next_key, prev_key, key, &mut s_temp);
    shift(page, keypos, end, length);
    keyinfo.store_key(&mut page[keypos..], key, prev_key, &mut s_temp);
    (end as isize + length) as usize
}

/// `remove_key`: takes the key at `keypos` out of a page of `page_end` bytes. Gives how much shorter it is, and the page that the pointer behind
/// the key names. `lastkey` holds the key before and gets this one.
fn remove_key(
    keyinfo: &MiKeydef,
    nod_flag: usize,
    start: usize,
    lastkey: &mut [u8],
    page: &mut [u8],
    page_end: usize,
) -> Option<(usize, u64)> {
    let mut keypos = start;
    if !keyinfo.is_var_length() {
        let length = keyinfo.keylength + nod_flag;
        let next_block = kpos(nod_flag, page, start + length);
        page.copy_within(start + length..page_end, start);
        return Some((length, next_block));
    }
    keyinfo.get_key(nod_flag, page, &mut keypos, lastkey)?;
    let next_block = kpos(nod_flag, page, keypos);
    let mut s_length = keypos - start;
    if keypos != page_end {
        if keyinfo.pack == PackKind::BinPack {
            let next_length = get_key_length(page, &mut keypos);
            let mut old = start;
            let prev_length = get_key_length(page, &mut old);
            let prev_pack_length = old - start;
            if next_length > prev_length {
                // The key behind leaned on bytes that were in this one.
                let more = next_length - prev_length;
                page[keypos - more..keypos].copy_from_slice(&lastkey[prev_length..next_length]);
                keypos -= more + prev_pack_length;
                store_key_length(page, &mut keypos, prev_length);
                s_length = keypos - prev_pack_length - start;
            }
        } else if keyinfo.seg[0].flag & SEG_PACK_KEY != 0 && page[keypos] & 128 != 0 {
            s_length = unpack_next(&keyinfo.seg[0], page, start, keypos, lastkey).unwrap_or(s_length);
        }
    }
    page.copy_within(start + s_length..page_end, start);
    Some((s_length, next_block))
}

/// The middle of `remove_key`: the key behind, which has its first bytes in common with the one that goes, gets them back as far as the key before
/// does not have them. Gives how many bytes go; `None`: all of the key.
fn unpack_next(seg: &HaKeyseg, page: &mut [u8], start: usize, mut keypos: usize, lastkey: &[u8]) -> Option<usize> {
    let wide = seg.length >= 127;
    let prev_pack_length = if wide { 2 } else { 1 };
    let length_at = |page: &[u8], pos: usize| {
        if wide {
            mi_korr(&page[pos..pos + 2]) as usize & 32767
        } else {
            usize::from(page[pos] & 127)
        }
    };
    let mut prev_length = length_at(page, start);
    if prev_length == 0 {
        // The same key as the one before.
        return None;
    }
    let mut next_length = length_at(page, keypos);
    keypos += prev_pack_length;
    if page[start] & 128 == 0 {
        prev_length = 0;
    }
    let mut last = usize::from(seg.flag & HA_NULL_PART != 0);
    let lastkey_length = get_key_length(lastkey, &mut last);
    let mut rest_length = 0;
    if next_length == 0 {
        next_length = lastkey_length;
    } else {
        rest_length = get_key_length(page, &mut keypos);
    }
    if next_length < prev_length {
        return None;
    }
    let more = next_length - prev_length;
    page[keypos - more..keypos].copy_from_slice(&lastkey[last + prev_length..last + next_length]);
    rest_length += more;
    let pack_length = if prev_length != 0 {
        get_pack_length(rest_length)
    } else {
        0
    };
    keypos -= more + pack_length + prev_pack_length;
    let s_length = keypos - start;
    if prev_length != 0 {
        page.copy_within(start..start + prev_pack_length, keypos);
        keypos += prev_pack_length;
        store_key_length(page, &mut keypos, rest_length);
    } else {
        rest_length += usize::from(seg.flag & HA_NULL_PART != 0);
        mi_store(&mut page[keypos..keypos + prev_pack_length], rest_length as u64);
    }
    Some(s_length)
}
