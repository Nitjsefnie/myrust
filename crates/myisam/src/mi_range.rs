// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/myisam/mi_range.cc.

//! How many rows about are between two keys, from where these stand in the pages on the way down.

use crate::mi_rkey::myisam_read_vec;
use crate::mi_search::{Found, kpos};
use crate::myisamdef::*;
use errors::HaError;
use handler::*;

impl MiInfo {
    /// `mi_records_in_range`
    pub fn mi_records_in_range(&mut self, inx: u32, min_key: Option<KeyRange>, max_key: Option<KeyRange>) -> u64 {
        self.sync_status();
        let s = self.s.clone();
        let Ok(keynr) = self.check_index(&s, inx) else {
            return HA_POS_ERROR;
        };
        self.readinfo(&s);
        self.update &= HA_STATE_CHANGED | HA_STATE_ROW_CHANGED;
        let keyinfo = &s.keyinfo[keynr];
        let _tree = s.concurrent_insert.then(|| s.key_root_lock[keynr].read());
        if keyinfo.key_alg == HA_KEY_ALG_RTREE {
            return self.rtree_records_in_range(&s, keynr, min_key);
        }
        let start_pos = min_key.map_or(0, |key| self.record_pos(&s, keynr, key));
        let end_pos = max_key.map_or(self.state.records.get() + 1, |key| self.record_pos(&s, keynr, key));
        if start_pos == HA_POS_ERROR || end_pos == HA_POS_ERROR {
            HA_POS_ERROR
        } else if end_pos < start_pos {
            0
        } else {
            (end_pos - start_pos).max(1)
        }
    }

    /// `_mi_record_pos`: how many rows about are before the key.
    fn record_pos(&mut self, s: &MyisamShare, keynr: usize, range: KeyRange) -> u64 {
        let keyinfo = &s.keyinfo[keynr];
        let mut key = std::mem::take(&mut self.lastkey2);
        let (mut key_len, _) = s.pack_key(keyinfo, &mut key, range.key, range.keypart_map);
        let nextflag = myisam_read_vec(range.flag);
        if nextflag & (SEARCH_FIND | SEARCH_NO_FIND | SEARCH_LAST) == 0 {
            key_len = USE_WHOLE_KEY;
        }
        let root = s.state.key_root[keynr].get();
        let pos = self.search_pos(s, keyinfo, &key, key_len, nextflag | SEARCH_UPDATE, root);
        self.lastkey2 = key;
        match pos {
            Ok(pos) if pos >= 0.0 => (pos * self.state.records.get() as f64 + 0.5) as u64,
            _ => HA_POS_ERROR,
        }
    }

    /// `_mi_search_pos`: between 0 and 1.
    fn search_pos(
        &mut self,
        s: &MyisamShare,
        keyinfo: &MiKeydef,
        key: &[u8],
        key_len: usize,
        nextflag: u32,
        page: u64,
    ) -> HaResult<f64> {
        if page == HA_OFFSET_ERROR {
            return Ok(0.5);
        }
        self.fetch_own_keypage(s, keyinfo, page)?;
        let nod_flag = s.test_if_nod(&self.buff);
        let found = keyinfo.bin_search(nod_flag, &self.buff, key, key_len, nextflag, &mut self.lastkey);
        let Found { flag, keypos, .. } = found.ok_or(HaError::CRASHED)?;
        let (keynr, max_keynr) = key_number(keyinfo, nod_flag, &self.buff, keypos);
        let down = kpos(nod_flag, &self.buff, keypos);
        let mut offset = 1.0;
        if flag != 0 {
            if flag < 0 || nod_flag != 0 {
                offset = self.search_pos(s, keyinfo, key, key_len, nextflag, down)?;
            }
        } else if nextflag & SEARCH_FIND != 0
            && nod_flag != 0
            && (keyinfo.flag() & (HA_NOSAME | u32::from(HA_NULL_PART)) != HA_NOSAME || key_len != USE_WHOLE_KEY)
        {
            offset = self.search_pos(s, keyinfo, key, key_len, SEARCH_FIND, down)?;
        }
        Ok((keynr as f64 + offset) / (max_keynr + 1) as f64)
    }
}

/// `_mi_keynr`: which key of the page this is, and how many there are.
fn key_number(keyinfo: &MiKeydef, nod_flag: usize, page: &[u8], keypos: usize) -> (usize, usize) {
    let end = mi_getint(page);
    let mut pos = 2 + nod_flag;
    if !keyinfo.is_var_length() {
        let length = keyinfo.keylength + nod_flag;
        return ((keypos - pos) / length, end.saturating_sub(pos) / length);
    }
    let mut buff: KeyBuff = [0; MI_MAX_KEY_BUFF];
    let (mut keynr, mut max_key) = (0, 0);
    while pos < end {
        if keyinfo.get_key(nod_flag, page, &mut pos, &mut buff).is_none() {
            return (0, max_key);
        }
        max_key += 1;
        if pos == keypos {
            keynr = max_key;
        }
    }
    (keynr, max_key)
}
