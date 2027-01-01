// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/myisam/mi_write.cc.

//! Writing a row, and putting a key into a tree: splitting pages, moving keys to the page beside, and keys that wait to be written in order.

use crate::mi_search::{Found, KeyParam, kpos};
use crate::my_compare::{ha_compare_text, ha_key_cmp};
use crate::myisamdef::*;
use errors::HaError;
use handler::*;

const MAX_POINTER_LENGTH: usize = 8;
pub const MI_MIN_SIZE_BULK_INSERT_TREE: u64 = 16384;
/// `sizeof(TREE_ELEMENT)`, and with a pointer to the key.
const TREE_ELEMENT_EXTRA_SIZE: usize = 32;

/// What a key that went down a tree leaves to the page above.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Upward {
    Done,
    /// The page was split, or shared its keys with another: `key` goes up.
    Insert,
}
use Upward::*;

/// The page above, where a pointer leads to the one that is being changed.
pub struct Father<'a> {
    pub buff: &'a mut [u8],
    pub keypos: usize,
    pub page: u64,
}

/// `TREE` of a bulk insert: keys that wait, until they take too much memory, and then go into the index in order.
#[derive(Debug, Default)]
pub struct BulkTree {
    keys: Vec<u8>,
    places: Vec<(usize, usize)>,
    allocated: usize,
    memory_limit: usize,
}

/// The number that says in a full-text key how many rows have the word, below 0 (`ft_sintXkorr`), and its weight else.
pub fn ft_sint_korr(bytes: &[u8]) -> i32 {
    i32::from_be_bytes(bytes[..4].try_into().expect("four bytes"))
}

impl MiInfo {
    /// A bulk insert collects the keys of this index.
    fn is_tree_inited(&self, keynr: usize) -> bool {
        self.bulk_insert.as_ref().is_some_and(|trees| trees[keynr].is_some())
    }

    /// `mi_write`
    pub fn mi_write(&mut self, record: &Record) -> HaResult<()> {
        self.sync_status();
        let s = self.s.clone();
        if s.options & HA_OPTION_READ_ONLY_DATA != 0 {
            return Err(HaError(libc::EACCES));
        }
        self.readinfo_for_write(&s)?;
        let state = self.state.clone();
        let dellink = s.state.dellink.get();
        let filepos = if dellink != HA_OFFSET_ERROR && !self.append_insert_at_end {
            dellink
        } else {
            state.data_file_length.get()
        };
        // `err2`
        let refused = if s.base.reloc == 1 && s.base.records == 1 && state.records.get() == 1 {
            Err(HaError::RECORD_FILE_FULL)
        } else if state.key_file_length.get() >= s.base.margin_key_file_length {
            Err(HaError::INDEX_FILE_FULL)
        } else {
            self.mark_file_changed(&s)
        };
        if let Err(e) = refused {
            self.writeinfo(&s);
            return Err(e);
        }
        let mut buff = std::mem::take(&mut self.lastkey2);
        let mut keynr = 0;
        let written = self.write_keys_and_row(&s, &mut buff, &mut keynr, record, filepos);
        if let Err(e) = written {
            self.undo_keys(&s, &mut buff, keynr, record, filepos, e);
            self.lastkey2 = buff;
            self.update = HA_STATE_CHANGED | HA_STATE_WRITTEN | HA_STATE_ROW_CHANGED;
            self.writeinfo(&s);
            return Err(e);
        }
        self.lastkey2 = buff;
        if s.base.auto_key != 0 {
            let auto = &s.state.auto_increment;
            auto.set(auto.get().max(s.retrieve_auto_increment(record)));
        }
        self.update = HA_STATE_CHANGED | HA_STATE_AKTIV | HA_STATE_WRITTEN | HA_STATE_ROW_CHANGED;
        state.records.add(1);
        self.lastpos = filepos;
        self.writeinfo(&s);
        if s.is_log_table.get() != 0 {
            self.update_status_now();
        }
        Ok(())
    }

    /// The keys one by one, then the row. `keynr` is the key that failed.
    fn write_keys_and_row(
        &mut self,
        s: &MyisamShare,
        buff: &mut [u8],
        keynr: &mut usize,
        record: &Record,
        filepos: u64,
    ) -> HaResult<()> {
        for (i, keyinfo) in s.keyinfo.iter().enumerate() {
            *keynr = i;
            if !s.is_key_active(i) {
                continue;
            }
            let _tree = (s.concurrent_insert && !self.is_tree_inited(i)).then(|| {
                keyinfo.version.add(1);
                s.key_root_lock[i].write()
            });
            if keyinfo.has(HA_FULLTEXT) {
                self.ft_add(s, i, buff, record, filepos)?;
            } else {
                let length = s.make_key(keyinfo, buff, record, filepos);
                self.ck_insert(s, i, buff, length)?;
            }
        }
        *keynr = s.base.keys;
        if s.has_checksum {
            self.checksum = s.calc_checksum(record);
        }
        if self.opt_flag & OPT_NO_ROWS == 0 {
            if s.options & HA_OPTION_PACK_RECORD != 0 {
                self.write_dynamic_record(s, record)?;
            } else {
                self.write_static_record(s, record)?;
            }
            self.state.checksum.add(self.checksum);
        }
        Ok(())
    }

    /// The end of `mi_write` after an error: the keys that were written go again, or the table is broken.
    pub fn undo_keys(
        &mut self,
        s: &MyisamShare,
        buff: &mut [u8],
        keynr: usize,
        record: &Record,
        filepos: u64,
        error: HaError,
    ) {
        if !matches!(
            error,
            HaError::FOUND_DUPP_KEY | HaError::RECORD_FILE_FULL | HaError::NULL_IN_SPATIAL | HaError::OUT_OF_MEM
        ) {
            return self.crashed_now(("mi_write.cc", 224));
        }
        for i in 0..s.base.keys {
            self.mi_flush_bulk_insert(i);
        }
        self.errkey = keynr as i32;
        for i in (0..keynr).rev() {
            if !s.is_key_active(i) {
                continue;
            }
            let _tree = (s.concurrent_insert && !self.is_tree_inited(i)).then(|| s.key_root_lock[i].write());
            let keyinfo = &s.keyinfo[i];
            let deleted = if keyinfo.has(HA_FULLTEXT) {
                self.ft_del(s, i, buff, record, filepos)
            } else {
                let length = s.make_key(keyinfo, buff, record, filepos);
                self.ck_delete(s, i, buff, length)
            };
            if deleted.is_err() {
                break;
            }
        }
    }

    /// `ck_insert`: `_mi_ck_write`, or that of an R-tree.
    pub fn ck_insert(&mut self, s: &MyisamShare, keynr: usize, key: &mut [u8], key_length: usize) -> HaResult<()> {
        if s.keyinfo[keynr].key_alg == HA_KEY_ALG_RTREE {
            return self.rtree_insert(s, keynr, key, key_length);
        }
        if !self.is_tree_inited(keynr) {
            return self.ck_write_btree(s, keynr, key, key_length);
        }
        // `_mi_ck_write_tree`, `tree_insert`
        let length = key_length + s.base.rec_reflength;
        let alloc_size = TREE_ELEMENT_EXTRA_SIZE + length;
        let tree = self
            .bulk_insert
            .as_ref()
            .and_then(|trees| trees[keynr].as_ref())
            .expect("asked above");
        if !tree.places.is_empty() && tree.allocated + alloc_size > tree.memory_limit {
            self.mi_flush_bulk_insert(keynr);
        }
        let tree = self
            .bulk_insert
            .as_mut()
            .and_then(|trees| trees[keynr].as_mut())
            .expect("asked above");
        tree.allocated += alloc_size;
        tree.places.push((tree.keys.len(), length));
        tree.keys.extend_from_slice(&key[..length]);
        Ok(())
    }

    /// `_mi_ck_write_btree`
    fn ck_write_btree(&mut self, s: &MyisamShare, keynr: usize, key: &mut [u8], key_length: usize) -> HaResult<()> {
        let keyinfo = &s.keyinfo[keynr];
        let comp_flag = if keyinfo.has(HA_SORT_ALLOWS_SAME) {
            SEARCH_BIGGER
        } else if keyinfo.has(HA_NOSAME | HA_FULLTEXT) {
            let equal = if keyinfo.has(HA_NULL_ARE_EQUAL) {
                SEARCH_NULL_ARE_EQUAL
            } else {
                0
            };
            SEARCH_FIND | SEARCH_UPDATE | equal
        } else {
            SEARCH_SAME
        };
        let root = &s.state.key_root[keynr];
        let mut new_root = root.get();
        let written = self.ck_real_write_btree(s, keyinfo, key, key_length, &mut new_root, comp_flag);
        root.set(new_root);
        if let Some(rows) = self.ft1_to_ft2.take() {
            written?;
            return self.ft_convert_to_ft2(s, keynr, key, rows);
        }
        written
    }

    /// `_mi_ck_real_write_btree`
    pub fn ck_real_write_btree(
        &mut self,
        s: &MyisamShare,
        keyinfo: &MiKeydef,
        key: &mut [u8],
        key_length: usize,
        root: &mut u64,
        comp_flag: u32,
    ) -> HaResult<()> {
        if *root == HA_OFFSET_ERROR
            || self.w_search(s, keyinfo, comp_flag, key, key_length, *root, None, true)? == Insert
        {
            return self.enlarge_root(s, keyinfo, key, root);
        }
        Ok(())
    }

    /// `_mi_enlarge_root`: a new root with this key alone, and the old one under it.
    pub fn enlarge_root(&mut self, s: &MyisamShare, keyinfo: &MiKeydef, key: &[u8], root: &mut u64) -> HaResult<()> {
        let nod_flag = if *root != HA_OFFSET_ERROR {
            s.base.key_reflength
        } else {
            0
        };
        let mut buff = std::mem::take(&mut self.buff);
        s.kpointer(&mut buff[2..], *root);
        let mut s_temp = KeyParam::default();
        let t_length = keyinfo.pack_key(nod_flag, None, None, key, &mut s_temp) as usize;
        mi_putint(&mut buff, t_length + 2 + nod_flag, nod_flag);
        keyinfo.store_key(&mut buff[2 + nod_flag..], key, None, &mut s_temp);
        (self.buff_used, self.page_changed) = (true, true);
        let result = self.new_page(s, keyinfo).and_then(|page| {
            *root = page;
            self.write_keypage(s, keyinfo, page, &buff)
        });
        self.buff = buff;
        result
    }

    /// `w_search`: goes down to the leaf where the key belongs.
    #[allow(clippy::too_many_arguments)]
    fn w_search(
        &mut self,
        s: &MyisamShare,
        keyinfo: &MiKeydef,
        mut comp_flag: u32,
        key: &mut [u8],
        key_length: usize,
        page: u64,
        father: Option<Father>,
        mut insert_last: bool,
    ) -> HaResult<Upward> {
        let search_key_length = if comp_flag & SEARCH_FIND != 0 {
            key_length
        } else {
            USE_WHOLE_KEY
        };
        let mut temp_buff = self.take_page_buff(keyinfo);
        self.fetch_keypage(s, keyinfo, page, &mut temp_buff)?;
        let mut keybuff: KeyBuff = [0; MI_MAX_KEY_BUFF];
        let nod_flag = s.test_if_nod(&temp_buff);
        let found = keyinfo.bin_search(nod_flag, &temp_buff, key, search_key_length, comp_flag, &mut keybuff);
        let mut found = found.ok_or_else(|| self.crashed())?;
        if found.flag == 0 {
            let mut keypos = found.keypos;
            let length = keyinfo.get_key(nod_flag, &temp_buff, &mut keypos, &mut keybuff);
            let dupp_key_pos = length.map_or(HA_OFFSET_ERROR, |length| s.dpos(&keybuff, length));
            if !keyinfo.has(HA_FULLTEXT) {
                self.dupp_key_pos = dupp_key_pos;
                return Err(HaError::FOUND_DUPP_KEY);
            }
            let mut off = 0;
            off += get_key_length(&keybuff, &mut off);
            let mut subkeys = ft_sint_korr(&keybuff[off..]);
            comp_flag = SEARCH_SAME;
            if subkeys < 0 {
                // The word has a tree of its own for its rows.
                let mut root = dupp_key_pos;
                let ft2 = &s.ft2_keyinfo;
                let mut off = 0;
                off += get_key_length(key, &mut off);
                keypos -= ft2.keylength + nod_flag;
                let written = self.ck_real_write_btree(s, ft2, &mut key[off..], 0, &mut root, comp_flag);
                let place = &mut temp_buff[keypos..keypos + ft2.keylength];
                s.dpointer(&mut place[HA_FT_WLEN..], root);
                subkeys -= 1;
                place[..HA_FT_WLEN].copy_from_slice(&subkeys.to_be_bytes());
                written?;
                self.write_keypage(s, ft2, page, &temp_buff)?;
                self.page_buffs.push(temp_buff);
                return Ok(Done);
            }
            let again = keyinfo.bin_search(nod_flag, &temp_buff, key, USE_WHOLE_KEY, comp_flag, &mut keybuff);
            found = again.ok_or_else(|| self.crashed())?;
        }
        let Found { keypos, last_key, .. } = found;
        insert_last &= last_key;
        let next_page = kpos(nod_flag, &temp_buff, keypos);
        let mut result = Insert;
        if next_page != HA_OFFSET_ERROR {
            let father = Father {
                buff: &mut temp_buff,
                keypos,
                page,
            };
            result = self.w_search(
                s,
                keyinfo,
                comp_flag,
                key,
                key_length,
                next_page,
                Some(father),
                insert_last,
            )?;
        }
        if result == Insert {
            let inserted = self.insert_key(
                s,
                keyinfo,
                key,
                &mut temp_buff,
                keypos,
                &mut keybuff,
                father,
                insert_last,
            );
            self.write_keypage(s, keyinfo, page, &temp_buff)?;
            result = inserted?;
        }
        self.page_buffs.push(temp_buff);
        Ok(result)
    }

    /// `_mi_insert`: puts the key into the page `anc_buff`. `key_buff` holds the key before the place.
    #[allow(clippy::too_many_arguments)]
    pub fn insert_key(
        &mut self,
        s: &MyisamShare,
        keyinfo: &MiKeydef,
        key: &mut [u8],
        anc_buff: &mut [u8],
        key_pos: usize,
        key_buff: &mut [u8],
        father: Option<Father>,
        mut insert_last: bool,
    ) -> HaResult<Upward> {
        let nod_flag = s.test_if_nod(anc_buff);
        let mut a_length = mi_getint(anc_buff);
        let endpos = a_length;
        let prev_key = (key_pos != 2 + nod_flag).then_some(&*key_buff);
        let mut s_temp = KeyParam::default();
        let next_key = (key_pos != endpos).then(|| &anc_buff[key_pos..]);
        let t_length = keyinfo.pack_key(nod_flag, next_key, prev_key, key, &mut s_temp);
        if t_length.unsigned_abs() >= keyinfo.maxlength * 2 + MAX_POINTER_LENGTH {
            return Err(self.crashed());
        }
        shift(anc_buff, key_pos, endpos, t_length);
        keyinfo.store_key(&mut anc_buff[key_pos..], key, prev_key, &mut s_temp);
        a_length = (a_length as isize + t_length) as usize;
        mi_putint(anc_buff, a_length, nod_flag);
        if a_length <= keyinfo.block_length {
            if keyinfo.block_length - a_length < 32
                && keyinfo.has(HA_FULLTEXT)
                && key_pos == endpos
                && s.base.key_reflength <= s.base.rec_reflength
                && s.is_packed()
            {
                self.take_rows_of_word(s, keyinfo, key, anc_buff, a_length, nod_flag);
            }
            return Ok(Done);
        }
        if nod_flag != 0 {
            insert_last = false;
        }
        match father {
            Some(father) if !keyinfo.is_var_length() && !insert_last => {
                self.balance_page(s, keyinfo, key, anc_buff, father)
            }
            _ => self.split_page(s, keyinfo, key, anc_buff, key_buff, insert_last),
        }
    }

    /// The end of `_mi_insert` for a full-text key: a page that is almost full with the rows of one word gives them away, for a tree of their own.
    fn take_rows_of_word(
        &mut self,
        s: &MyisamShare,
        keyinfo: &MiKeydef,
        key: &[u8],
        anc_buff: &mut [u8],
        a_length: usize,
        nod_flag: usize,
    ) {
        let mut b = 2 + nod_flag;
        let blen = usize::from(anc_buff[b]);
        b += 1;
        let mut a = 0;
        let alen = get_key_length(key, &mut a);
        let Some(cs) = keyinfo.seg[0].charset else { return };
        if alen != blen || ha_compare_text(cs, &key[a..a + alen], &anc_buff[b..b + blen], false) != 0 {
            return;
        }
        // The word itself stays with the first row; each other row stands in the page as the same word, a length of two bytes.
        let ft2len = s.ft2_keyinfo.keylength;
        let mut rows = Vec::new();
        if nod_flag == 0 {
            b += blen + ft2len + 2;
            while b < a_length {
                rows.extend_from_slice(&anc_buff[b..b + ft2len]);
                b += ft2len + 2;
            }
            mi_putint(anc_buff, 2 + blen + ft2len + 2, 0);
        }
        self.ft1_to_ft2 = Some(rows);
    }

    /// `_mi_split_page`: the second half of the page goes into a new one, and the key between them up.
    pub fn split_page(
        &mut self,
        s: &MyisamShare,
        keyinfo: &MiKeydef,
        key: &mut [u8],
        buff: &mut [u8],
        key_buff: &mut [u8],
        insert_last_key: bool,
    ) -> HaResult<Upward> {
        if is_last_index(s, keyinfo, self.lastinx) {
            self.page_changed = true;
        }
        self.buff_used = true;
        let nod_flag = s.test_if_nod(buff);
        let key_ref_length = 2 + nod_flag;
        let split = if insert_last_key {
            find_last_pos(keyinfo, buff, key_buff)
        } else {
            find_half_pos(nod_flag, keyinfo, buff, key_buff)
        };
        let (length, _, mut key_pos) = split.ok_or_else(|| self.crashed())?;
        let a_length = mi_getint(buff);
        mi_putint(buff, length, nod_flag);
        let mut own = std::mem::take(&mut self.buff);
        // The pointer before the first key of the new page.
        own[2..2 + nod_flag].copy_from_slice(&buff[key_pos - nod_flag..key_pos]);
        let result = (|| {
            let new_pos = self.new_page(s, keyinfo)?;
            // `_mi_move_key`
            let moved = keyinfo.key_length(key_buff);
            key[..moved].copy_from_slice(&key_buff[..moved]);
            s.kpointer(&mut key[moved..], new_pos);
            let taken = keyinfo.get_key(nod_flag, buff, &mut key_pos, key_buff);
            taken.ok_or_else(|| self.crashed())?;
            let mut s_temp = KeyParam::default();
            let t_length = keyinfo.pack_key(nod_flag, None, None, key_buff, &mut s_temp) as usize;
            let rest = a_length - key_pos;
            let start = key_ref_length + t_length;
            own[start..start + rest].copy_from_slice(&buff[key_pos..a_length]);
            keyinfo.store_key(&mut own[key_ref_length..], key_buff, None, &mut s_temp);
            mi_putint(&mut own, rest + t_length + key_ref_length, nod_flag);
            self.write_keypage(s, keyinfo, new_pos, &own)?;
            Ok(Insert)
        })();
        self.buff = own;
        result
    }

    /// `_mi_balance_page`: a full page shares its keys with the one beside it, or the two become three.
    fn balance_page(
        &mut self,
        s: &MyisamShare,
        keyinfo: &MiKeydef,
        key: &mut [u8],
        curr_buff: &mut [u8],
        father: Father,
    ) -> HaResult<Upward> {
        let k_length = keyinfo.keylength;
        let reflength = s.base.key_reflength;
        let father_keylength = k_length + reflength;
        let nod_flag = s.test_if_nod(curr_buff);
        let curr_keylength = k_length + nod_flag;
        self.page_changed = true;
        let Father {
            buff: father_buff,
            keypos: mut father_pos,
            page: father_page,
        } = father;
        let right =
            (father_pos != mi_getint(father_buff) && self.state.records.get() & 1 != 0) || father_pos == 2 + reflength;
        let next_page = if right {
            kpos(reflength, father_buff, father_pos + father_keylength)
        } else {
            father_pos -= father_keylength;
            kpos(reflength, father_buff, father_pos)
        };
        self.fetch_own_keypage(s, keyinfo, next_page)?;
        let mut own = std::mem::take(&mut self.buff);
        let result = (|| {
            let (own, extra_buff) = own.split_at_mut(s.base.max_key_block_length);
            let father_key = father_pos..father_pos + k_length;
            let (curr_buff, buff) = if right {
                (curr_buff, &mut *own)
            } else {
                (&mut *own, curr_buff)
            };
            let left_length = mi_getint(curr_buff);
            let right_length = mi_getint(buff);
            let keys = (left_length + right_length - 4 - nod_flag * 2) / curr_keylength;
            let other = if right { right_length } else { left_length };
            if other + curr_keylength <= keyinfo.block_length {
                let new_left_length = 2 + nod_flag + keys / 2 * curr_keylength;
                let new_right_length = 2 + nod_flag + keys.div_ceil(2) * curr_keylength;
                mi_putint(curr_buff, new_left_length, nod_flag);
                mi_putint(buff, new_right_length, nod_flag);
                if left_length < new_left_length {
                    // Keys go from the right page to the left one.
                    let pos = left_length + k_length;
                    curr_buff[left_length..pos].copy_from_slice(&father_buff[father_key.clone()]);
                    let length = new_left_length - left_length - k_length;
                    curr_buff[pos..pos + length].copy_from_slice(&buff[2..2 + length]);
                    let pos = 2 + length;
                    father_buff[father_key].copy_from_slice(&buff[pos..pos + k_length]);
                    buff.copy_within(pos + k_length..pos + k_length + new_right_length - 2, 2);
                } else {
                    buff.copy_within(2..right_length, new_right_length - right_length + 2);
                    let length = new_right_length - right_length - k_length;
                    buff[2 + length..2 + length + k_length].copy_from_slice(&father_buff[father_key.clone()]);
                    let pos = new_left_length;
                    father_buff[father_key].copy_from_slice(&curr_buff[pos..pos + k_length]);
                    buff[2..2 + length].copy_from_slice(&curr_buff[pos + k_length..pos + k_length + length]);
                }
                self.write_keypage(s, keyinfo, next_page, own)?;
                self.write_keypage(s, keyinfo, father_page, father_buff)?;
                return Ok(Done);
            }
            // Both are full.
            let mut new_left_length = 2 + nod_flag + (keys + 1) / 3 * curr_keylength;
            let new_right_length = new_left_length;
            if keys == 5 {
                new_left_length -= curr_keylength;
            }
            let extra_length =
                nod_flag + left_length + right_length - new_left_length - new_right_length - curr_keylength;
            mi_putint(curr_buff, new_left_length, nod_flag);
            mi_putint(buff, new_right_length, nod_flag);
            mi_putint(extra_buff, extra_length + 2, nod_flag);
            let pos = right_length - extra_length;
            extra_buff[2..2 + extra_length].copy_from_slice(&buff[pos..right_length]);
            let mut tmp_part_key: KeyBuff = [0; MI_MAX_KEY_BUFF];
            tmp_part_key[..k_length].copy_from_slice(&buff[pos - k_length..pos]);
            let from = pos + extra_length + 2 - right_length;
            let stays = right_length - extra_length - k_length - 2;
            buff.copy_within(
                from..from + stays,
                new_right_length + extra_length + k_length + 2 - right_length,
            );
            let pos = new_left_length;
            let length = left_length - new_left_length - k_length;
            buff[2..2 + length].copy_from_slice(&curr_buff[pos + k_length..pos + k_length + length]);
            buff[2 + length..2 + length + k_length].copy_from_slice(&father_buff[father_key.clone()]);
            let (low, high) = (&curr_buff[pos..pos + k_length], &tmp_part_key[..k_length]);
            let (up, father_gets) = if right { (low, high) } else { (high, low) };
            key[..k_length].copy_from_slice(up);
            father_buff[father_key].copy_from_slice(father_gets);
            let new_pos = self.new_page(s, keyinfo)?;
            s.kpointer(&mut key[k_length..], new_pos);
            let (own_page, extra_page) = if right {
                (new_pos, next_page)
            } else {
                (next_page, new_pos)
            };
            self.write_keypage(s, keyinfo, own_page, own)?;
            self.write_keypage(s, keyinfo, extra_page, extra_buff)?;
            Ok(Insert)
        })();
        self.buff = own;
        result
    }

    /// `mi_init_bulk_insert`
    pub fn mi_init_bulk_insert(&mut self, mut cache_size: u64, rows: u64) {
        let s = self.s.clone();
        let waits = |i: usize| !s.keyinfo[i].has(HA_NOSAME) && s.base.auto_key != i + 1 && s.is_key_active(i);
        let keys: Vec<usize> = (0..s.base.keys).filter(|&i| waits(i)).collect();
        if keys.is_empty() || keys.len() as u64 * MI_MIN_SIZE_BULK_INSERT_TREE > cache_size {
            return;
        }
        let total: u64 = keys
            .iter()
            .map(|&i| (s.keyinfo[i].maxlength + TREE_ELEMENT_EXTRA_SIZE) as u64)
            .sum();
        if rows != 0 && rows * total < cache_size {
            cache_size = rows;
        } else {
            cache_size /= total * 16;
        }
        let tree = |i: usize| BulkTree {
            memory_limit: cache_size as usize * s.keyinfo[i].maxlength,
            ..BulkTree::default()
        };
        self.bulk_insert = Some((0..s.base.keys).map(|i| waits(i).then(|| tree(i))).collect());
    }

    /// `mi_flush_bulk_insert`, `keys_free`
    pub fn mi_flush_bulk_insert(&mut self, keynr: usize) {
        let Some(tree) = self.bulk_insert.as_mut().and_then(|trees| trees[keynr].take()) else {
            return;
        };
        let BulkTree {
            mut keys,
            mut places,
            memory_limit,
            ..
        } = tree;
        let s = self.s.clone();
        let keyinfo = &s.keyinfo[keynr];
        {
            let _tree = s.concurrent_insert.then(|| {
                keyinfo.version.add(1);
                s.key_root_lock[keynr].write()
            });
            places.sort_unstable_by(|a, b| {
                ha_key_cmp(&keyinfo.seg, &keys[a.0..], &keys[b.0..], USE_WHOLE_KEY, SEARCH_SAME).cmp(&0)
            });
            let mut key: KeyBuff = [0; MI_MAX_KEY_BUFF];
            for (place, length) in places.drain(..) {
                key[..length].copy_from_slice(&keys[place..place + length]);
                // What goes wrong here MySQL does not tell either.
                let _ = self.ck_write_btree(&s, keynr, &mut key, length - s.base.rec_reflength);
            }
        }
        keys.clear();
        if let Some(trees) = &mut self.bulk_insert {
            trees[keynr] = Some(BulkTree {
                keys,
                places,
                allocated: 0,
                memory_limit,
            });
        }
    }

    /// `mi_end_bulk_insert`
    pub fn mi_end_bulk_insert(&mut self) {
        if self.bulk_insert.is_some() {
            for i in 0..self.s.base.keys {
                self.mi_flush_bulk_insert(i);
            }
            self.bulk_insert = None;
        }
    }
}

/// Makes room in a page for `by` bytes at `from`, or takes them out.
pub fn shift(page: &mut [u8], from: usize, end: usize, by: isize) {
    if by > 0 {
        page.copy_within(from..end, from + by as usize);
    } else {
        page.copy_within(from + by.unsigned_abs()..end, from);
    }
}

/// The search that goes on in `buff` is in this index.
pub fn is_last_index(s: &MyisamShare, keyinfo: &MiKeydef, lastinx: i32) -> bool {
    let last = usize::try_from(lastinx).ok().and_then(|i| s.keyinfo.get(i));
    last.is_some_and(|last| std::ptr::eq(last, keyinfo))
}

/// `_mi_find_half_pos`: where the middle key of the page stands, its length, and where the next one stands. `key` gets it.
pub fn find_half_pos(
    nod_flag: usize,
    keyinfo: &MiKeydef,
    page: &[u8],
    key: &mut [u8],
) -> Option<(usize, usize, usize)> {
    let first = 2 + nod_flag;
    let length = mi_getint(page) - first;
    if !keyinfo.is_var_length() {
        let key_ref_length = keyinfo.keylength + nod_flag;
        let end = first + length / (key_ref_length * 2) * key_ref_length;
        key[..key_ref_length].copy_from_slice(&page[end..end + key_ref_length]);
        return Some((end, keyinfo.keylength, end + key_ref_length));
    }
    let end = first + length / 2 - first;
    let mut pos = first;
    key[0] = 0;
    loop {
        let last = pos;
        let length = keyinfo.get_key(nod_flag, page, &mut pos, key)?;
        if pos >= end {
            return Some((last, length, pos));
        }
    }
}

/// `_mi_find_last_pos`: the same of the last key but one, of a leaf.
fn find_last_pos(keyinfo: &MiKeydef, page: &[u8], key: &mut [u8]) -> Option<(usize, usize, usize)> {
    let length = mi_getint(page) - 2;
    if !keyinfo.is_var_length() {
        let keylength = keyinfo.keylength;
        let end = 2 + (length / keylength - 2) * keylength;
        key[..keylength].copy_from_slice(&page[end..end + keylength]);
        return Some((end, keylength, end + keylength));
    }
    let end = 2 + length - 2;
    let mut key_buff: KeyBuff = [0; MI_MAX_KEY_BUFF];
    key[0] = 0;
    let (mut pos, mut last, mut prev) = (2, 2, 2);
    let (mut length, mut last_length) = (0, 0);
    while pos < end {
        prev = last;
        last = pos;
        last_length = length;
        key[..length].copy_from_slice(&key_buff[..length]);
        length = keyinfo.get_key(0, page, &mut pos, &mut key_buff)?;
    }
    Some((prev, last_length, last))
}
