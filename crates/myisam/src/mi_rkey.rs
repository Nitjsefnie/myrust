// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/myisam/mi_rkey.cc, mi_rfirst.cc, mi_rlast.cc, mi_rnext.cc, mi_rnext_same.cc, mi_rprev.cc, mi_rrnd.cc,
// mi_scan.cc, mi_rsame.cc, mi_rsamepos.cc.

//! Reading rows: by a key, the one behind or before the last, one by one, and by their place.

use crate::my_compare::ha_key_cmp;
use crate::myisamdef::*;
use errors::HaError;
use handler::*;

/// The pushed condition on the columns of the index, asked before the row is read.
pub type IndexCond<'a> = Option<&'a mut dyn FnMut(&Record) -> HaResult<IcpResult>>;

pub const MBR_CONTAIN: u32 = 512;
pub const MBR_INTERSECT: u32 = 1024;
pub const MBR_WITHIN: u32 = 2048;
pub const MBR_DISJOINT: u32 = 4096;
pub const MBR_EQUAL: u32 = 8192;

/// `myisam_read_vec`: how a key is searched for.
pub fn myisam_read_vec(flag: RkeyFunction) -> u32 {
    use RkeyFunction::*;
    match flag {
        ReadKeyExact => SEARCH_FIND,
        ReadKeyOrNext => SEARCH_FIND | SEARCH_BIGGER,
        ReadKeyOrPrev => SEARCH_FIND | SEARCH_SMALLER,
        ReadAfterKey => SEARCH_NO_FIND | SEARCH_BIGGER,
        ReadBeforeKey => SEARCH_NO_FIND | SEARCH_SMALLER,
        ReadPrefix => SEARCH_FIND | SEARCH_PREFIX,
        ReadPrefixLast => SEARCH_LAST,
        ReadPrefixLastOrPrev => SEARCH_LAST | SEARCH_SMALLER,
        MbrContain => MBR_CONTAIN,
        MbrIntersect => MBR_INTERSECT,
        MbrWithin => MBR_WITHIN,
        MbrDisjoint => MBR_DISJOINT,
        MbrEqual => MBR_EQUAL,
        NearestNeighbor => 0,
    }
}

/// `myisam_readnext_vec`: and how the search goes on.
fn myisam_readnext_vec(flag: RkeyFunction) -> u32 {
    use RkeyFunction::*;
    match flag {
        ReadKeyOrPrev | ReadBeforeKey | ReadPrefixLast | ReadPrefixLastOrPrev => SEARCH_SMALLER,
        _ => SEARCH_BIGGER,
    }
}

impl MiInfo {
    /// `read_record`
    #[inline]
    pub fn read_record(&mut self, s: &MyisamShare, pos: u64, record: &mut Record) -> HaResult<()> {
        if self.read_key_only {
            self.read_key_record(s, record)
        } else if s.options & HA_OPTION_PACK_RECORD != 0 {
            self.read_dynamic_record(s, pos, record)
        } else {
            self.read_static_record(s, pos, record)
        }
    }

    /// `read_rnd`
    fn read_rnd(&mut self, s: &MyisamShare, record: &mut Record, pos: u64, skip: bool) -> HaResult<()> {
        if s.options & HA_OPTION_PACK_RECORD != 0 {
            self.read_rnd_dynamic_record(s, record, pos, skip)
        } else {
            self.read_rnd_static_record(s, record, pos)
        }
    }

    /// The row of `lastkey` is not wanted: another session has written it since, or the condition does not hold. `OUT_OF_RANGE` ends the scan.
    fn is_passed(
        &mut self,
        s: &MyisamShare,
        keyinfo: &MiKeydef,
        cond: &mut IndexCond,
        record: &mut Record,
        always_old: bool,
    ) -> HaResult<bool> {
        if !always_old && self.lastpos >= self.state.data_file_length.get() {
            return Ok(true);
        }
        let Some(cond) = cond else {
            return Ok(false);
        };
        // `mi_check_index_cond`
        let key = &self.lastkey[..self.lastkey_length];
        if s.put_key_in_record(keyinfo, key, false, record).is_none() {
            return Err(self.crashed());
        }
        match cond(record)? {
            IcpResult::NoMatch => Ok(true),
            IcpResult::Match => Ok(false),
            IcpResult::OutOfRange => Err(HaError::END_OF_FILE),
        }
    }

    /// `mi_rkey`
    pub fn mi_rkey(&mut self, record: &mut Record, inx: u32, range: KeyRange, mut cond: IndexCond) -> HaResult<()> {
        self.sync_status();
        let s = self.s.clone();
        let keynr = self.check_index(&s, inx)?;
        self.update &= HA_STATE_CHANGED | HA_STATE_ROW_CHANGED;
        let search_flag = range.flag;
        self.last_key_func = search_flag;
        let keyinfo = &s.keyinfo[keynr];
        let mut key = std::mem::take(&mut self.lastkey2);
        let (key_length, used) = s.pack_key(keyinfo, &mut key, range.key, range.keypart_map);
        self.readinfo(&s);
        let found = {
            let _tree = s.concurrent_insert.then(|| s.key_root_lock[keynr].read());
            self.find_key(&s, keynr, &key, key_length, used, search_flag, &mut cond, record)
        };
        let error = found.and_then(|()| {
            self.last_rkey_length = if keyinfo.has(HA_VAR_LENGTH_KEY) {
                keyinfo.key_length_part(&self.lastkey, used)
            } else {
                key_length
            };
            self.set_rnext_same_key = true;
            self.read_record(&s, self.lastpos, record)
        });
        if let Err(e) = error {
            self.lastpos = HA_OFFSET_ERROR;
            self.set_rnext_same_key = true;
            // So that the scan can go on from here.
            self.lastkey[..key_length].copy_from_slice(&key[..key_length]);
            self.last_rkey_length = key_length;
            self.lastkey[key_length..key_length + s.base.rec_reflength].fill(0);
            self.lastkey_length = key_length + s.base.rec_reflength;
            if search_flag == RkeyFunction::ReadAfterKey {
                self.update |= HA_STATE_NEXT_FOUND;
            }
            self.lastkey2 = key;
            return Err(e);
        }
        self.lastkey2 = key;
        self.update |= HA_STATE_AKTIV;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn find_key(
        &mut self,
        s: &MyisamShare,
        keynr: usize,
        key: &[u8],
        key_length: usize,
        used: usize,
        search_flag: RkeyFunction,
        cond: &mut IndexCond,
        record: &mut Record,
    ) -> HaResult<()> {
        let keyinfo = &s.keyinfo[keynr];
        let nextflag = myisam_read_vec(search_flag);
        let whole = nextflag & (SEARCH_FIND | SEARCH_NO_FIND | SEARCH_LAST) == 0;
        let use_key_length = if whole { USE_WHOLE_KEY } else { key_length };
        if keyinfo.key_alg == HA_KEY_ALG_RTREE {
            return self.rtree_find_first(s, keynr, key, use_key_length, nextflag);
        }
        let root = s.state.key_root[keynr].get();
        if !self.search(s, keyinfo, key, use_key_length, nextflag, root)? {
            return Err(HaError::KEY_NOT_FOUND);
        }
        let exact = search_flag == RkeyFunction::ReadKeyExact;
        // With the whole of a key that is exact there is at most one row that others have not just written.
        let always_old = exact && used == keyinfo.keysegs;
        loop {
            match self.is_passed(s, keyinfo, cond, record, always_old) {
                Ok(false) => break,
                Ok(true) => {}
                Err(HaError::END_OF_FILE) => return Err(HaError::KEY_NOT_FOUND),
                Err(e) => return Err(e),
            }
            if !self.search_next(s, keyinfo, myisam_readnext_vec(search_flag), root)? {
                return Err(HaError::KEY_NOT_FOUND);
            }
            if exact && ha_key_cmp(&keyinfo.seg, key, &self.lastkey, use_key_length, SEARCH_FIND) != 0 {
                return Err(HaError::KEY_NOT_FOUND);
            }
        }
        if self.lastpos >= self.state.data_file_length.get() {
            return Err(HaError::KEY_NOT_FOUND);
        }
        Ok(())
    }

    /// `mi_rfirst`
    pub fn mi_rfirst(&mut self, record: &mut Record, inx: u32, cond: IndexCond) -> HaResult<()> {
        self.lastpos = HA_OFFSET_ERROR;
        self.update |= HA_STATE_PREV_FOUND;
        self.mi_rnext(record, inx, cond)
    }

    /// `mi_rlast`
    pub fn mi_rlast(&mut self, record: &mut Record, inx: u32, cond: IndexCond) -> HaResult<()> {
        self.lastpos = HA_OFFSET_ERROR;
        self.update |= HA_STATE_NEXT_FOUND;
        self.mi_rprev(record, inx, cond)
    }

    /// `mi_rnext`: behind the last row, or the first one.
    pub fn mi_rnext(&mut self, record: &mut Record, inx: u32, cond: IndexCond) -> HaResult<()> {
        self.step(record, inx, cond, false)
    }

    /// `mi_rprev`
    pub fn mi_rprev(&mut self, record: &mut Record, inx: u32, cond: IndexCond) -> HaResult<()> {
        self.step(record, inx, cond, true)
    }

    fn step(&mut self, record: &mut Record, inx: u32, mut cond: IndexCond, back: bool) -> HaResult<()> {
        self.sync_status();
        let s = self.s.clone();
        let keynr = self.check_index(&s, inx)?;
        let (flag, here, there) = if back {
            (SEARCH_SMALLER, HA_STATE_PREV_FOUND, HA_STATE_NEXT_FOUND)
        } else {
            (SEARCH_BIGGER, HA_STATE_NEXT_FOUND, HA_STATE_PREV_FOUND)
        };
        let from_the_edge = self.lastpos == HA_OFFSET_ERROR && self.update & there != 0;
        self.readinfo(&s);
        let changed = self.test_if_changed(&s);
        let keyinfo = &s.keyinfo[keynr];
        let root = s.state.key_root[keynr].get();
        let mut update_mask = here;
        let mut found;
        {
            let _tree = s.concurrent_insert.then(|| s.key_root_lock[keynr].read());
            found = if keyinfo.key_alg == HA_KEY_ALG_RTREE {
                self.rtree_step(&s, keynr, from_the_edge, back)
            } else if from_the_edge && back {
                self.search_last(&s, keyinfo, root)
            } else if from_the_edge {
                self.search_first(&s, keyinfo, root)
            } else if changed {
                self.search_from_last(&s, keyinfo, flag, root)
            } else {
                self.search_next(&s, keyinfo, flag, root)
            };
            if from_the_edge && !back && found != Ok(true) {
                update_mask |= HA_STATE_PREV_FOUND;
            }
            while found == Ok(true) {
                match self.is_passed(&s, keyinfo, &mut cond, record, !s.concurrent_insert) {
                    Ok(false) => break,
                    Ok(true) => found = self.search_next(&s, keyinfo, flag, root),
                    Err(e) => {
                        self.lastpos = HA_OFFSET_ERROR;
                        return Err(e);
                    }
                }
            }
        }
        self.update &= HA_STATE_CHANGED | HA_STATE_ROW_CHANGED;
        self.update |= update_mask;
        match found {
            Ok(true) => {}
            Ok(false) | Err(HaError::KEY_NOT_FOUND) => return Err(HaError::END_OF_FILE),
            Err(e) => return Err(e),
        }
        self.read_record(&s, self.lastpos, record)?;
        self.update |= HA_STATE_AKTIV;
        Ok(())
    }

    /// `mi_rnext_same`: the next row with the key that `mi_rkey` was asked for.
    pub fn mi_rnext_same(&mut self, record: &mut Record, mut cond: IndexCond) -> HaResult<()> {
        self.sync_status();
        let s = self.s.clone();
        let keynr = match usize::try_from(self.lastinx) {
            Ok(keynr) if self.lastpos != HA_OFFSET_ERROR => keynr,
            _ => return Err(HaError::WRONG_INDEX),
        };
        self.readinfo(&s);
        let keyinfo = &s.keyinfo[keynr];
        let root = s.state.key_root[keynr].get();
        let mut result = Ok(());
        {
            let _tree = s.concurrent_insert.then(|| s.key_root_lock[keynr].read());
            if keyinfo.key_alg == HA_KEY_ALG_RTREE {
                if self.rtree_find_next(&s, keynr, myisam_read_vec(self.last_key_func)) != Ok(true) {
                    result = Err(HaError::END_OF_FILE);
                    self.lastpos = HA_OFFSET_ERROR;
                }
            } else {
                if self.set_rnext_same_key {
                    self.rnext_same_key.clear();
                    self.rnext_same_key
                        .extend_from_slice(&self.lastkey[..self.last_rkey_length]);
                    self.set_rnext_same_key = false;
                }
                loop {
                    match self.search_next(&s, keyinfo, SEARCH_BIGGER, root) {
                        Ok(true) => {}
                        Ok(false) => result = Err(HaError::END_OF_FILE),
                        Err(HaError::KEY_NOT_FOUND) => result = Err(HaError::END_OF_FILE),
                        Err(e) => result = Err(e),
                    }
                    if result.is_err() {
                        break;
                    }
                    let length = self.last_rkey_length;
                    if ha_key_cmp(&keyinfo.seg, &self.lastkey, &self.rnext_same_key, length, SEARCH_FIND) != 0 {
                        result = Err(HaError::END_OF_FILE);
                        self.lastpos = HA_OFFSET_ERROR;
                        break;
                    }
                    match self.is_passed(&s, keyinfo, &mut cond, record, false) {
                        Ok(false) => break,
                        Ok(true) => {}
                        Err(e) => {
                            result = Err(e);
                            self.lastpos = HA_OFFSET_ERROR;
                            break;
                        }
                    }
                }
            }
        }
        self.update &= HA_STATE_CHANGED | HA_STATE_ROW_CHANGED;
        self.update |= HA_STATE_NEXT_FOUND;
        result?;
        self.read_record(&s, self.lastpos, record)?;
        self.update |= HA_STATE_AKTIV;
        Ok(())
    }

    /// `mi_rrnd`: the row at `filepos`.
    pub fn mi_rrnd(&mut self, record: &mut Record, filepos: u64) -> HaResult<()> {
        self.sync_status();
        let s = self.s.clone();
        self.lastinx = -1;
        self.update &= HA_STATE_CHANGED | HA_STATE_ROW_CHANGED;
        self.read_rnd(&s, record, filepos, false)
    }

    /// `mi_scan_init`
    pub fn mi_scan_init(&mut self) {
        self.sync_status();
        self.nextpos = 0;
        self.lastinx = -1;
    }

    /// `mi_scan`
    #[inline]
    pub fn mi_scan(&mut self, record: &mut Record) -> HaResult<()> {
        let s = self.s.clone();
        self.update &= HA_STATE_CHANGED | HA_STATE_ROW_CHANGED;
        self.read_rnd(&s, record, self.nextpos, true)
    }

    /// `mi_rsame`: the last row once more; with an index it is where the next one is read from.
    pub fn mi_rsame(&mut self, record: &mut Record, inx: Option<u32>) -> HaResult<()> {
        self.sync_status();
        let s = self.s.clone();
        if inx.is_some_and(|inx| !s.is_key_active(inx as usize)) {
            return Err(HaError::WRONG_INDEX);
        }
        if self.lastpos == HA_OFFSET_ERROR || self.update & HA_STATE_DELETED != 0 {
            return Err(HaError::KEY_NOT_FOUND);
        }
        self.update &= HA_STATE_CHANGED | HA_STATE_ROW_CHANGED;
        self.readinfo(&s);
        if let Some(inx) = inx {
            let keynr = inx as usize;
            let keyinfo = &s.keyinfo[keynr];
            self.lastinx = inx as i32;
            self.lastkey_length = s.make_key(keyinfo, &mut self.lastkey, record, self.lastpos);
            let _tree = s.concurrent_insert.then(|| s.key_root_lock[keynr].read());
            let _ = self.search_from_last(&s, keyinfo, SEARCH_SAME, s.state.key_root[keynr].get());
        }
        self.read_record(&s, self.lastpos, record).map_err(|e| match e {
            HaError::RECORD_DELETED => HaError::KEY_NOT_FOUND,
            e => e,
        })
    }

    /// `mi_rsame_with_pos`
    pub fn mi_rsame_with_pos(&mut self, record: &mut Record, inx: i32, filepos: u64) -> HaResult<()> {
        self.sync_status();
        let s = self.s.clone();
        self.update &= HA_STATE_CHANGED | HA_STATE_ROW_CHANGED;
        self.read_rnd(&s, record, filepos, false).map_err(|e| match e {
            HaError::RECORD_DELETED => HaError::KEY_NOT_FOUND,
            e => e,
        })?;
        self.lastpos = filepos;
        self.lastinx = inx;
        if let Ok(keynr) = usize::try_from(inx) {
            self.lastkey_length = s.make_key(&s.keyinfo[keynr], &mut self.lastkey, record, filepos);
            self.update |= HA_STATE_KEY_CHANGED;
        }
        Ok(())
    }
}
