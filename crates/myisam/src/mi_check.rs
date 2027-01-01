// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/myisam/mi_check.cc.

//! Checking a table and making it anew: CHECK, ANALYZE, REPAIR and OPTIMIZE TABLE, and the keys that a big INSERT leaves for the end.
//!
//! A packed table and the switches that only `myisamchk` has are left out.

use crate::mf_keycache::FlushType;
use crate::mi_dynrec::*;
use crate::mi_open::mi_open_datafile;
use crate::mi_search::{KeyParam, kpos};
use crate::my_compare::{ha_key_cmp, ha_key_cmp_diff};
use crate::myisamdef::*;
use crate::sort::KeySort;
use errors::HaError;
use handler::*;
use session::{GLOBAL, KilledState, Thd};
use std::fs::{File, OpenOptions};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::sync::Arc;

/// `BUFFERS_WHEN_SORTING`: as many levels a tree can have.
const SORT_KEY_BLOCKS: usize = 16;
const READ_BUFFER: usize = 1 << 18;
const DATA_TMP_EXT: &str = ".TMD";
const INDEX_TMP_EXT: &str = ".TMM";

pub const UPDATE_TIME: u32 = 1;
pub const UPDATE_STAT: u32 = 2;
pub const UPDATE_AUTO_INC: u32 = 8;
pub const UPDATE_OPEN_COUNT: u32 = 16;

/// `MI_STATS_METHOD_…`, as `myisam_stats_method` numbers them.
const NULLS_NOT_EQUAL: u64 = 0;
const IGNORE_NULLS: u64 = 2;

/// Something was wrong, and a message says what.
const FAILED: HaError = HaError(-1);

/// How many rows differ in the first 1, 2, … parts of a key.
pub type Counts = [u64; MI_MAX_KEY_SEG + 1];

/// `MI_CHECK`
#[derive(Default)]
pub struct MiCheck {
    /// `T_…`
    pub testflag: u32,
    pub stats_method: u64,
    pub sort_buffer_length: u64,
    /// The messages in their order: of which kind, and the text.
    pub messages: Vec<(&'static str, String)>,
    pub warning_printed: bool,
    pub error_printed: bool,
    pub retry_repair: bool,
    pub record_checksum: u32,
    pub glob_crc: u32,
    pub key_file_blocks: u64,
    pub key_crc: Vec<u32>,
    pub rec_per_key_part: Vec<u32>,
    pub unique_count: Counts,
    pub notnull_count: Counts,
}

impl MiCheck {
    pub fn has(&self, flags: u32) -> bool {
        self.testflag & flags != 0
    }
    /// `mi_check_print_error`; the error is for who called.
    pub fn error(&mut self, text: String) -> HaError {
        self.error_printed = true;
        self.messages.push(("error", text));
        FAILED
    }
    pub fn warning(&mut self, text: String) {
        self.warning_printed = true;
        self.messages.push(("warning", text));
    }
    fn info(&mut self, text: String) {
        self.messages.push(("info", text));
    }
    /// The data file itself is broken: a repair has to write it again.
    fn no_quick(&mut self) {
        self.testflag |= T_RETRY_WITHOUT_QUICK;
    }
}

fn killed(thd: &Thd) -> HaResult<()> {
    if thd.shared.killed() == KilledState::NotKilled {
        Ok(())
    } else {
        Err(FAILED)
    }
}

/// `mi_byte_checksum`
fn mi_byte_checksum(bytes: &[u8]) -> u32 {
    bytes
        .iter()
        .fold(0, |crc: u32, &b| crc.rotate_left(1).wrapping_add(b.into()))
}

/// `calc_checksum`: 1 + 2 + … + `count`.
fn calc_checksum(count: u64) -> u32 {
    let (a, b) = (count, count.wrapping_add(1));
    if a & 1 != 0 {
        a.wrapping_mul(b >> 1) as u32
    } else {
        (a >> 1).wrapping_mul(b) as u32
    }
}

/// `ha_find_null`: the number of the first part that is NULL.
fn find_null(segs: &[HaKeyseg], key: &[u8]) -> usize {
    let mut pos = 0;
    for (i, seg) in segs.iter().enumerate() {
        if seg.key_type == END {
            return i;
        }
        if seg.null_bit != 0 {
            pos += 1;
            if key[pos - 1] == 0 {
                return i;
            }
        }
        pos += if seg.has_length() {
            get_key_length(key, &mut pos)
        } else {
            seg.length
        };
    }
    segs.len()
}

/// Counts in which part a key differs from the one before; `stats_method` says how NULL counts.
fn count_parts(
    method: u64,
    segs: &[HaKeyseg],
    last: Option<&[u8]>,
    key: &[u8],
    unique: &mut Counts,
    notnull: &mut Counts,
) {
    let mut first_null = 0;
    if let Some(last) = last {
        let mut diff = [0; 2];
        let nulls = if method == 1 {
            SEARCH_SAME | SEARCH_FIND
        } else {
            SEARCH_FIND | SEARCH_NULL_ARE_NOT_EQUAL
        };
        ha_key_cmp_diff(segs, last, key, USE_WHOLE_KEY, nulls, &mut diff);
        unique[diff[0] - 1] += 1;
        if method == IGNORE_NULLS {
            first_null = diff[0] - 1 + find_null(&segs[diff[0] - 1..], &key[diff[1]..]);
        }
    } else if method == IGNORE_NULLS {
        first_null = find_null(segs, key);
    }
    notnull[..first_null].iter_mut().for_each(|n| *n += 1);
}

/// `update_key_parts`: how many rows have one value of the first 1, 2, … parts.
fn update_key_parts(rec_per_key: &mut [u32], unique: &Counts, notnull: Option<&Counts>, records: u64) {
    let (mut count, mut tuples) = (0, records);
    for (part, n) in rec_per_key.iter_mut().enumerate() {
        count += unique[part];
        let mut unique_tuples = count + 1;
        if let Some(notnull) = notnull {
            tuples = notnull[part];
            unique_tuples -= records - tuples;
        }
        let rows = match (unique_tuples, count) {
            (0, _) => 1,
            (_, 0) => tuples,
            _ => (tuples + unique_tuples / 2) / unique_tuples,
        };
        *n = rows.clamp(1, u32::MAX.into()) as u32;
    }
}

/// The file of rows, read from the start to the end, and now and then elsewhere (`_mi_read_cache`).
struct ReadCache {
    file: Arc<File>,
    buff: Vec<u8>,
    start: u64,
    end_of_file: u64,
}

impl ReadCache {
    fn new(file: Arc<File>) -> HaResult<ReadCache> {
        let end_of_file = file.metadata().map_err(io_error)?.len();
        Ok(ReadCache {
            file,
            buff: Vec::new(),
            start: 0,
            end_of_file,
        })
    }

    /// As many bytes as there are.
    fn read(&mut self, to: &mut [u8], pos: u64) -> usize {
        let inside = |c: &ReadCache| pos >= c.start && pos + to.len() as u64 <= c.start + c.buff.len() as u64;
        if !inside(self) && to.len() <= READ_BUFFER {
            self.buff.resize(READ_BUFFER, 0);
            let length = self.end_of_file.saturating_sub(pos).min(READ_BUFFER as u64) as usize;
            self.buff.truncate(length);
            self.start = pos;
            if self.file.read_exact_at(&mut self.buff, pos).is_err() {
                self.buff.clear();
            }
        }
        if inside(self) {
            let from = (pos - self.start) as usize;
            to.copy_from_slice(&self.buff[from..from + to.len()]);
            return to.len();
        }
        let length = (self.end_of_file.saturating_sub(pos)).min(to.len() as u64) as usize;
        if self.file.read_exact_at(&mut to[..length], pos).is_ok() {
            length
        } else {
            0
        }
    }

    /// The head of a block; `false` at the end of the file.
    fn head(&mut self, block: &mut BlockInfo, pos: u64) -> bool {
        let mut header = [0; MI_BLOCK_INFO_HEADER_LENGTH];
        let length = self.read(&mut header, pos);
        block.header = header;
        length >= 3
    }
}

/// `MI_SORT_PARAM` and `SORT_INFO`: what a repair knows of the rows it goes through.
struct SortParam<'a> {
    cache: ReadCache,
    pos: u64,
    max_pos: u64,
    filepos: u64,
    start_recpos: u64,
    fix_datafile: bool,
    master: bool,
    calc_checksum: bool,
    key: usize,
    record: &'a mut Record,
    dupp: u64,
}

/// `SORT_KEY_BLOCKS`: the page of a level of the tree that is being filled.
struct KeyBlock {
    buff: Vec<u8>,
    end_pos: usize,
    lastkey: KeyBuff,
    last_length: usize,
    inited: bool,
}

impl MiKeydef {
    /// How many parts its statistics have: those that the user has named.
    fn stat_parts(&self) -> usize {
        if self.columns.is_empty() {
            self.keysegs
        } else {
            self.columns.len()
        }
    }

    /// Bytes of a key in the sort buffer.
    fn sort_length(&self, reflength: usize) -> u64 {
        let of_part = |seg: &HaKeyseg| {
            let pack = if seg.flag & HA_SPACE_PACK != 0 {
                get_pack_length(seg.length)
            } else {
                0
            };
            let var = seg.flag & (HA_BLOB_PART | HA_VAR_LENGTH_PART) != 0;
            let var = if var { 2 + usize::from(seg.length >= 127) } else { 0 };
            seg.length + pack + var + usize::from(seg.flag & HA_NULL_PART != 0)
        };
        (reflength + self.segs().iter().map(of_part).sum::<usize>()) as u64
    }

    /// `mi_too_big_key_for_sort`
    fn is_too_big_for_sort(&self, rows: u64) -> bool {
        let packed = self.has(HA_BINARY_PACK_KEY | HA_VAR_LENGTH_KEY | HA_FULLTEXT);
        let limit = GLOBAL.myisam_max_sort_file_size.get();
        self.has(HA_SPATIAL) || (packed && rows.saturating_mul(self.maxlength as u64) > limit)
    }
}

/// The first lines of `_create_index_by_sort`: the buffer holds a key of each run that `records` keys make.
fn fits_sort_buffer(records: u64, sort_length: u64, memory: u64) -> bool {
    /// `sizeof(BUFFPEK)`
    const BUFFPEK: u64 = 48;
    let one = sort_length + 8;
    if (records + 1).saturating_mul(one) <= memory {
        return true;
    }
    let mut runs = 1;
    loop {
        let keys = memory.saturating_sub(BUFFPEK * runs) / one;
        if keys <= 1 || keys < runs {
            return false;
        }
        let now = records / (keys - 1) + 1;
        if now == runs {
            return true;
        }
        runs = now;
    }
}

/// `mi_test_if_sort_rep`
pub fn mi_test_if_sort_rep(s: &MyisamShare, rows: u64, key_map: u64) -> bool {
    key_map != 0 && !s.keyinfo.iter().any(|key| key.is_too_big_for_sort(rows))
}

impl MiInfo {
    /// `mi_disable_non_unique_index`: a big INSERT into an empty table leaves these keys for the end.
    pub fn mi_disable_non_unique_index(&mut self, rows: u64) {
        let s = self.s.clone();
        for (i, key) in s.keyinfo.iter().enumerate() {
            let waits = !key.has(HA_NOSAME | HA_SPATIAL | HA_AUTO_KEY) && s.base.auto_key != i + 1;
            if waits && !key.is_too_big_for_sort(rows) {
                s.state.key_map.set(s.state.key_map.get() & !(1 << i));
                self.update |= HA_STATE_CHANGED;
            }
        }
    }

    /// `chk_status`
    pub fn chk_status(&mut self, param: &mut MiCheck) {
        let state = &self.s.state;
        if state.changed.has(STATE_CRASHED_ON_REPAIR.into()) {
            param.warning("Table is marked as crashed and last repair failed".into());
        } else if self.s.is_crashed() {
            param.warning("Table is marked as crashed".into());
        }
        let count = state.open_count.get();
        if count != u32::from(self.s.global_changed.get() != 0) {
            let who = if count == 1 {
                "client is using or hasn't"
            } else {
                "clients are using or haven't"
            };
            param.warning(format!("{count} {who} closed the table properly"));
        }
    }

    /// `chk_size`
    pub fn chk_size(&mut self, param: &mut MiCheck) -> HaResult<()> {
        let s = self.s.clone();
        let kfile = s.kfile.read();
        let _ = s.key_cache.read().flush_key_blocks(&kfile, FlushType::Keep);
        let length = |file: &File| file.metadata().map_or(0, |m| m.len());
        let mut result = Ok(());
        let (size, should) = (length(&kfile.file), self.state.key_file_length.get());
        if size < should && s.state.key_map.get() != 0 {
            result = Err(param.error(format!("Size of indexfile is: {size}        Should be: {should}")));
        } else if size != should {
            param.warning(format!("Size of indexfile is: {size}      Should be: {should}"));
        }
        let almost = |used: u64, max: u64| used as f64 > max as f64 * 0.9;
        if almost(should, s.base.margin_key_file_length) {
            let max = s.base.max_key_file_length - 1;
            param.warning(format!("Keyfile is almost full, {should} of {max} used"));
        }
        let (size, should) = (length(&self.dfile), self.state.data_file_length.get());
        if size != should {
            self.state.data_file_length.set(size);
            if size < should {
                result = Err(param.error(format!("Size of datafile is: {size}         Should be: {should}")));
                param.no_quick();
            } else {
                param.warning(format!("Size of datafile is: {size}       Should be: {should}"));
            }
        }
        if almost(size, s.base.max_data_file_length) {
            let max = s.base.max_data_file_length - 1;
            param.warning(format!("Datafile is almost full, {size} of {max} used"));
        }
        result
    }

    /// `chk_del`: the chain of deleted rows.
    pub fn chk_del(&mut self, thd: &Thd, param: &mut MiCheck) -> HaResult<()> {
        param.record_checksum = 0;
        let checked = self.chk_delete_chain(thd, param);
        if checked == Err(HaError::CRASHED) {
            param.no_quick();
            return Err(param.error("record delete-link-chain corrupted".into()));
        }
        checked
    }

    fn chk_delete_chain(&mut self, thd: &Thd, param: &mut MiCheck) -> HaResult<()> {
        let s = self.s.clone();
        let is_packed = s.options & HA_OPTION_PACK_RECORD != 0;
        let length = if is_packed { 20 } else { s.base.rec_reflength + 1 };
        let deleted = self.state.del.get();
        if deleted == 0 {
            return Ok(());
        }
        let (mut next, mut old, mut empty, mut left) = (s.state.dellink.get(), 0, 0, deleted);
        while left > 0 && next != HA_OFFSET_ERROR {
            killed(thd)?;
            if next >= self.state.data_file_length.get() {
                return Err(HaError::CRASHED);
            }
            let mut buff = [0; 20];
            if self.file_read(&mut buff[..length], next).is_err() {
                return Err(param.error(format!("Can't read delete-link at filepos: {next}")));
            }
            if buff[0] != 0 {
                let _ = param.error(format!("Record at pos: {next} is not remove-marked"));
                return Err(HaError::CRASHED);
            }
            if is_packed {
                if empty != 0 && mi_korr(&buff[12..]) != old {
                    let _ = param.error(format!(
                        "Deleted block at {next} doesn't point back at previous delete link"
                    ));
                    return Err(HaError::CRASHED);
                }
                old = next;
                next = mi_korr(&buff[4..12]);
                empty += mi_korr(&buff[1..4]);
            } else {
                param.record_checksum = param.record_checksum.wrapping_add(next as u32);
                next = s.rec_pos(&buff[1..length]);
                empty += s.base.pack_reclength as u64;
            }
            left -= 1;
        }
        if empty != self.state.empty.get() {
            let should = self.state.empty.get();
            param.warning(format!(
                "Found {empty} deleted space in delete link chain. Should be {should}"
            ));
        }
        if next != HA_OFFSET_ERROR {
            let _ = param.error(format!(
                "Found more than the expected {deleted} deleted rows in delete link chain"
            ));
            return Err(HaError::CRASHED);
        }
        if left != 0 {
            let found = deleted - left;
            let _ = param.error(format!(
                "Found {found} deleted rows in delete link chain. Should be {deleted}"
            ));
            return Err(HaError::CRASHED);
        }
        Ok(())
    }

    /// `check_k_link`: the chain of free pages of one size.
    fn check_k_link(&mut self, thd: &Thd, param: &mut MiCheck, nr: usize) -> HaResult<()> {
        let s = self.s.clone();
        let block_size = ((nr + 1) * MI_MIN_KEY_BLOCK_LENGTH) as u64;
        let end = self.state.key_file_length.get();
        let mut next = s.state.key_del[nr].get();
        let mut left = end / block_size;
        while next != HA_OFFSET_ERROR && left > 0 {
            killed(thd)?;
            if next + block_size > end {
                let text = format!("key block size: {block_size}  file_length: {end}");
                return Err(param.error(format!("Invalid key block position: {next}  {text}")));
            }
            if next & (MI_MIN_KEY_BLOCK_LENGTH as u64 - 1) != 0 {
                return Err(self.misaligned(param, next));
            }
            let mut link = [0; 8];
            if s.key_cache.read().read(&s.kfile.read(), next, &mut link).is_err() {
                return Err(param.error(format!("key cache read error for block: {next}")));
            }
            next = u64::from_be_bytes(link);
            left -= 1;
            param.key_file_blocks += block_size;
        }
        if next == HA_OFFSET_ERROR { Ok(()) } else { Err(FAILED) }
    }

    fn misaligned(&self, param: &mut MiCheck, page: u64) -> HaError {
        let least = MI_MIN_KEY_BLOCK_LENGTH;
        param.error(format!(
            "Mis-aligned key block: {page}  minimum key block length: {least}"
        ))
    }

    /// `chk_key`: all keys, and how many rows each value has.
    pub fn chk_key(&mut self, thd: &mut Thd, param: &mut MiCheck, record: &mut Record) -> HaResult<()> {
        let s = self.s.clone();
        param.key_file_blocks = s.base.keystart;
        for nr in 0..s.state.key_del.len() {
            if self.check_k_link(thd, param, nr).is_err() {
                return Err(param.error("key delete-link-chain corrupted".into()));
            }
        }
        let init_checksum = param.record_checksum;
        let records = self.state.records.get();
        let mut old_checksum = 0;
        if !s.is_packed() {
            let rows = (records + self.state.del.get()).wrapping_sub(1);
            old_checksum = calc_checksum(rows).wrapping_mul(s.base.pack_reclength as u32);
        }
        param.rec_per_key_part = s.state.rec_per_key_part.iter().map(Shared32::get).collect();
        param.key_crc = vec![0; s.base.keys];
        let (mut place, mut compared) = (0, false);
        for (i, keyinfo) in s.keyinfo.iter().enumerate() {
            let parts = place..place + keyinfo.stat_parts();
            place = parts.end;
            if !s.is_key_active(i) {
                continue;
            }
            param.record_checksum = init_checksum;
            (param.unique_count, param.notnull_count) = (Counts::default(), Counts::default());
            let is_plain = !keyinfo.has(HA_FULLTEXT | HA_SPATIAL);
            let root = s.state.key_root[i].get();
            if root != HA_OFFSET_ERROR || (records != 0 && !keyinfo.has(HA_FULLTEXT)) {
                let mut buff = self.take_page_buff(keyinfo);
                if root == HA_OFFSET_ERROR || self.fetch_keypage(&s, keyinfo, root, &mut buff).is_err() {
                    return Err(param.error(format!("Can't read indexpage from filepos: {}", root as i64)));
                }
                param.key_file_blocks += keyinfo.block_length as u64;
                let (mut keys, mut crc) = (0, 0);
                self.chk_index(thd, param, keyinfo, root, &buff, &mut keys, &mut crc)?;
                self.page_buffs.push(buff);
                param.key_crc[i] = crc;
                if is_plain {
                    if keys != records {
                        return Err(param.error(format!("Found {keys} keys of {records}")));
                    }
                    if !compared && (s.is_packed() || param.has(T_DONT_CHECK_CHECKSUM)) {
                        old_checksum = param.record_checksum;
                    } else if old_checksum != param.record_checksum {
                        return Err(param.error(if i == 0 {
                            "Key 1 doesn't point at all records".into()
                        } else {
                            format!("Key {} doesn't point at same records that key 1", i + 1)
                        }));
                    }
                    compared = true;
                }
                if s.base.auto_key == i + 1 {
                    self.chk_auto_increment(param, i, record);
                }
            }
            if param.has(T_STATISTICS) {
                let notnull = (param.stats_method == IGNORE_NULLS).then_some(&param.notnull_count);
                update_key_parts(
                    &mut param.rec_per_key_part[parts],
                    &param.unique_count,
                    notnull,
                    records,
                );
            }
        }
        param.record_checksum = if compared {
            old_checksum.wrapping_sub(init_checksum)
        } else {
            0
        };
        Ok(())
    }

    fn chk_auto_increment(&mut self, param: &mut MiCheck, key: usize, record: &mut Record) {
        let s = self.s.clone();
        self.lastinx = key as i32;
        if self.read_key_record(&s, record).is_ok() {
            let (most, next) = (s.retrieve_auto_increment(record), s.state.auto_increment.get());
            if most > next {
                param.warning(format!(
                    "Auto-increment value: {next} is smaller than max used value: {most}"
                ));
            }
        }
        let _ = self.mi_extra(HaExtra::Keyread);
        let zeros = [0; 16];
        let range = KeyRange {
            key: &zeros,
            keypart_map: 1,
            flag: RkeyFunction::ReadKeyExact,
        };
        if self.mi_rkey(record, key as u32, range, None).is_ok() {
            let printed = param.warning_printed;
            param.warning("Found row where the auto_increment column has the value 0".into());
            param.warning_printed = printed;
        }
        let _ = self.mi_extra(HaExtra::NoKeyread);
    }

    /// `chk_index_down`
    #[allow(clippy::too_many_arguments)]
    fn chk_index_down(
        &mut self,
        thd: &Thd,
        param: &mut MiCheck,
        keyinfo: &MiKeydef,
        page: u64,
        keys: &mut u64,
        crc: &mut u32,
    ) -> HaResult<()> {
        let s = self.s.clone();
        let block_length = keyinfo.block_length as u64;
        let end = self.state.key_file_length.get();
        if page.saturating_add(block_length) > end {
            let size = s.kfile.read().file.metadata().map_or(0, |m| m.len());
            let _ = param.error(format!(
                "Invalid key block position: {page}  key block size: {block_length}  file_length: {end}"
            ));
            if page.saturating_add(block_length) > size {
                return Err(FAILED);
            }
            // The state says less than there is: go on with the length of the file.
            self.state.key_file_length.set(size & !(block_length - 1));
        }
        if page & (MI_MIN_KEY_BLOCK_LENGTH as u64 - 1) != 0 {
            return Err(self.misaligned(param, page));
        }
        let mut buff = self.take_page_buff(keyinfo);
        if self.fetch_keypage(&s, keyinfo, page, &mut buff).is_err() {
            return Err(param.error(format!("Can't read key from filepos: {page}")));
        }
        param.key_file_blocks += block_length;
        self.chk_index(thd, param, keyinfo, page, &buff, keys, crc)?;
        self.page_buffs.push(buff);
        Ok(())
    }

    /// `chk_index`: a page and all below it.
    #[allow(clippy::too_many_arguments)]
    fn chk_index(
        &mut self,
        thd: &Thd,
        param: &mut MiCheck,
        keyinfo: &MiKeydef,
        page: u64,
        buff: &[u8],
        keys: &mut u64,
        crc: &mut u32,
    ) -> HaResult<()> {
        let s = self.s.clone();
        if keyinfo.has(HA_SPATIAL) {
            return Ok(());
        }
        let comp_flag = if keyinfo.has(HA_NOSAME) {
            SEARCH_FIND | SEARCH_UPDATE
        } else {
            SEARCH_SAME
        };
        let nod_flag = s.test_if_nod(buff);
        let (mut keypos, endpos) = (2 + nod_flag, mi_getint(buff));
        let mut key: KeyBuff = [0; MI_MAX_KEY_BUFF];
        // Before the first key of the page `lastkey` is what the page above had last.
        let mut length = 0;
        loop {
            killed(thd)?;
            self.lastkey[..length].copy_from_slice(&key[..length]);
            self.lastkey_length = length;
            if nod_flag != 0 {
                self.chk_index_down(thd, param, keyinfo, kpos(nod_flag, buff, keypos), keys, crc)?;
            }
            if keypos >= endpos {
                break;
            }
            let Some(n) = keyinfo
                .get_key(nod_flag, buff, &mut keypos, &mut key)
                .filter(|_| keypos <= endpos)
            else {
                return Err(param.error(format!("Wrong key block length at page: {page}")));
            };
            length = n;
            *keys += 1;
            if *keys > 1 {
                let order = ha_key_cmp(&keyinfo.seg, &self.lastkey, &key, length, comp_flag);
                if order >= 0 {
                    let twice = comp_flag & SEARCH_FIND != 0 && order == 0;
                    let what = if twice {
                        "Found duplicated key"
                    } else {
                        "Key in wrong position"
                    };
                    return Err(param.error(format!("{what} at page {page}")));
                }
            }
            if param.has(T_STATISTICS) {
                let last = (*keys > 1).then_some(&self.lastkey[..]);
                let counts = (&mut param.unique_count, &mut param.notnull_count);
                count_parts(param.stats_method, &keyinfo.seg, last, &key, counts.0, counts.1);
            }
            *crc = crc.wrapping_add(mi_byte_checksum(&key[..length - s.base.rec_reflength]));
            let record = s.dpos(&key, length);
            if keyinfo.has(HA_FULLTEXT) {
                let mut off = 0;
                off += get_key_length(&key, &mut off);
                let subkeys = i64::from(crate::mi_write::ft_sint_korr(&key[off..]));
                if subkeys < 0 {
                    let mut rows = 0;
                    self.chk_index_down(thd, param, &s.ft2_keyinfo, record, &mut rows, crc)?;
                    if rows as i64 + subkeys != 0 {
                        return Err(param.error(format!(
                            "Number of words in the 2nd level tree does not match the number in the header. Parent word in on the page {page}, offset {keypos}"
                        )));
                    }
                    *keys += rows - 1;
                    continue;
                }
            }
            if record >= self.state.data_file_length.get() {
                let text = "that points to record outside datafile";
                return Err(param.error(format!("Found key at page {page} {text}")));
            }
            param.record_checksum = param.record_checksum.wrapping_add(record as u32);
        }
        if keypos != endpos {
            return Err(param.error(format!(
                "Keyblock size at page {page} is not correct.  Block length: {endpos}  key length: {keypos}"
            )));
        }
        Ok(())
    }

    /// `chk_data_link`: all rows; with `extend` each key of each row is looked for.
    pub fn chk_data_link(&mut self, thd: &Thd, param: &mut MiCheck, record: &mut Record, extend: bool) -> HaResult<()> {
        let s = self.s.clone();
        let mut cache = ReadCache::new(self.dfile.clone())?;
        let end = self.state.data_file_length.get();
        let pack_reclength = s.base.pack_reclength as u64;
        let mut totals = Totals::default();
        let mut key_checksum = vec![0_u32; s.base.keys];
        let (mut records, mut rows_checksum, mut failed) = (0, 0_u32, false);
        let mut pos = 0;
        param.glob_crc = 0;
        while pos < end {
            killed(thd)?;
            let start = pos;
            if s.options & HA_OPTION_PACK_RECORD != 0 {
                match self.chk_dynamic_row(param, &mut cache, record, &mut pos, &mut totals) {
                    Ok(true) => {}
                    Ok(false) => continue,
                    Err(HaError::WRONG_IN_RECORD) => {
                        failed = true;
                        continue;
                    }
                    Err(e) => {
                        param.no_quick();
                        return Err(e);
                    }
                }
            } else {
                if cache.read(&mut record.buf[..s.base.reclength], pos) < s.base.reclength {
                    param.no_quick();
                    let text = "when reading datafile at record";
                    return Err(param.error(format!("got error: {} {text}: {records}", HaError::WRONG_IN_RECORD.0)));
                }
                pos += pack_reclength;
                totals.splits += 1;
                if record.buf[0] == 0 {
                    totals.del_blocks += 1;
                    totals.del_length += pack_reclength;
                    continue;
                }
                param.glob_crc = param.glob_crc.wrapping_add(s.calc_checksum(record));
                totals.used += pack_reclength;
            }
            rows_checksum = rows_checksum.wrapping_add(start as u32);
            records += 1;
            for (i, keyinfo) in s.keyinfo.iter().enumerate() {
                if !s.is_key_active(i) || keyinfo.has(HA_FULLTEXT) {
                    continue;
                }
                let mut key = std::mem::take(&mut self.lastkey2);
                let length = s.make_key(keyinfo, &mut key, record, start);
                let root = s.state.key_root[i].get();
                let found = !extend || self.search(&s, keyinfo, &key, length, SEARCH_SAME, root) == Ok(true);
                key_checksum[i] = key_checksum[i].wrapping_add(mi_byte_checksum(&key[..length]));
                self.lastkey2 = key;
                if !found {
                    param.no_quick();
                    return Err(param.error(format!("Record at: {start:>10}  Can't find key for index: {:2}", i + 1)));
                }
            }
        }
        let should = self.state.records.get();
        let mut result = if failed { Err(FAILED) } else { Ok(()) };
        if records != should {
            result = Err(param.error(format!("Record-count is not ok; is {records}   Should be: {should}")));
        } else if param.record_checksum != 0 && param.record_checksum != rows_checksum {
            result = Err(param.error("Keypointers and record positions doesn't match".into()));
        } else if s.has_checksum && param.glob_crc != self.state.checksum.get() {
            param.warning("Record checksum is not the same as checksum stored in the index file\n".into());
            result = Err(FAILED);
        } else if !extend {
            for (i, keyinfo) in s.keyinfo.iter().enumerate() {
                if key_checksum[i] != param.key_crc[i] && !keyinfo.has(HA_FULLTEXT | HA_SPATIAL) {
                    let text = "doesn't match checksum for records";
                    result = Err(param.error(format!("Checksum for key: {:2} {text}", i + 1)));
                }
            }
        }
        self.chk_totals(param, &totals, end);
        result
    }

    fn chk_totals(&self, param: &mut MiCheck, totals: &Totals, end: u64) {
        let Totals {
            used,
            empty,
            del_length,
            del_blocks,
            splits,
        } = *totals;
        let should = self.state.empty.get();
        if del_length != should {
            param.warning(format!("Found {del_length} deleted space.   Should be {should}"));
        }
        let all = used + empty + del_length;
        if all != end {
            param.warning(format!(
                "Found {used} record-data and {empty} unused data and {del_length} deleted-data"
            ));
            param.warning(format!("Total {all}, Should be: {end}"));
        }
        let should = self.state.del.get();
        if del_blocks != should {
            param.warning(format!(
                "Found {del_blocks:>10} deleted blocks       Should be: {should}"
            ));
        }
        let should = self.s.state.split.get();
        if splits != should {
            param.warning(format!("Found {splits} key parts. Should be: {should}"));
        }
    }

    /// The row at `pos`, which goes behind its first block. `Ok(false)`: it is deleted; `WRONG_IN_RECORD`: this row is broken, go on.
    fn chk_dynamic_row(
        &mut self,
        param: &mut MiCheck,
        cache: &mut ReadCache,
        record: &mut Record,
        pos: &mut u64,
        totals: &mut Totals,
    ) -> HaResult<bool> {
        let s = self.s.clone();
        let end = self.state.data_file_length.get();
        let start = *pos;
        let mut block = BlockInfo::default();
        let (mut next, mut left, mut to, mut length) = (start, 0, REC_BUFF_OFFSET, 0);
        let mut is_first = true;
        loop {
            if !cache.head(&mut block, next) {
                let code = HaError::WRONG_IN_RECORD.0;
                return Err(param.error(format!("got error: {code} when reading datafile at record: {start}")));
            }
            if next & (MI_DYN_ALIGN_SIZE as u64 - 1) != 0 {
                return Err(param.error(format!("Wrong aligned block at {next}")));
            }
            let kind = block.decode(next);
            if kind & BLOCK_SYNC_ERROR != 0 {
                if !is_first {
                    return Err(param.error(format!("Unexpected byte: {} at link: {next}", block.header[0])));
                }
                *pos = block.filepos + block.block_len as u64;
                return Ok(false);
            }
            if kind & BLOCK_DELETED != 0 {
                if block.block_len < s.base.min_block_length {
                    let length = block.block_len;
                    return Err(param.error(format!("Deleted block with impossible length {length} at {start}")));
                }
                let outside = |link| link != HA_OFFSET_ERROR && link >= end;
                if outside(block.next_filepos) || outside(block.prev_filepos) {
                    return Err(param.error(format!("Delete link points outside datafile at {start}")));
                }
                totals.del_blocks += 1;
                totals.del_length += block.block_len as u64;
                totals.splits += 1;
                *pos = block.filepos + block.block_len as u64;
                return Ok(false);
            }
            if kind & BLOCK_ERROR != 0 {
                let [a, b, c, ..] = block.header;
                return Err(param.error(format!("Wrong bytesec: {a}-{b}-{c} at linkstart: {next}")));
            }
            let mut wrong = |text: String| {
                let _ = param.error(text);
                Err(HaError::WRONG_IN_RECORD)
            };
            let block_end = block.filepos + block.block_len as u64;
            if is_first {
                *pos = block_end;
            }
            if block_end > end {
                return wrong(format!("Recordlink that points outside datafile at {start}"));
            }
            totals.splits += 1;
            if is_first {
                length = block.rec_len;
                left = length;
                if length > s.base.max_pack_length {
                    return wrong(format!("Found too long record ({length}) at {start}"));
                }
                self.alloc_rec_buff(length);
                is_first = false;
            }
            if left < block.data_len {
                return wrong(format!("Found too long record ({}) at {start}", block.data_len));
            }
            cache.read(&mut self.rec_buff[to..to + block.data_len], block.filepos);
            to += block.data_len;
            totals.used += block.filepos - next + block.data_len as u64;
            totals.empty += (block.block_len - block.data_len) as u64;
            left -= block.data_len;
            if left == 0 {
                break;
            }
            if kind & BLOCK_LAST != 0 {
                return wrong(format!("Wrong record length {} of {length} at {start}", length - left));
            }
            if end < block.next_filepos {
                let at = block.filepos;
                return wrong(format!("Found next-recordlink that points outside datafile at {at}"));
            }
            next = block.next_filepos;
        }
        let packed = &self.rec_buff[REC_BUFF_OFFSET..REC_BUFF_OFFSET + length];
        if s.rec_unpack(record, packed).is_err() {
            let _ = param.error(format!("Found wrong record at {start}"));
            return Err(HaError::WRONG_IN_RECORD);
        }
        let crc = s.calc_checksum(record);
        if !s.rec_check(record, packed, crc, s.has_checksum) {
            let _ = param.error(format!("Found wrong packed record at {start}"));
            return Err(HaError::WRONG_IN_RECORD);
        }
        param.glob_crc = param.glob_crc.wrapping_add(crc);
        Ok(true)
    }

    /// `update_state_info`: the head of the .MYI is written whole.
    pub fn update_state_info(&mut self, param: &mut MiCheck, update: u32) -> HaResult<()> {
        let s = self.s.clone();
        let state = &s.state;
        if update & UPDATE_OPEN_COUNT != 0 {
            state.open_count.set(0);
            s.global_changed.set(0);
        }
        if update & UPDATE_STAT != 0 {
            state.rec_per_key_rows.set(self.state.records.get());
            state.changed.remove(STATE_NOT_ANALYZED.into());
            if self.state.records.get() != 0 {
                for (n, &new) in state.rec_per_key_part.iter().zip(&param.rec_per_key_part) {
                    n.set(new);
                    if new == 0 {
                        state.changed.insert(STATE_NOT_ANALYZED.into());
                    }
                }
            }
        }
        let mut written = Ok(());
        if update & (UPDATE_STAT | UPDATE_TIME | UPDATE_AUTO_INC) != 0 {
            if update & UPDATE_TIME != 0 {
                state.check_time.set(crate::mi_create::now());
                if state.create_time.get() == 0 {
                    state.create_time.set(state.check_time.get());
                }
            }
            if self.lock_type == LockType::Write {
                self.update_status_now();
            }
            written = state.write(&s.kfile.read().file, true);
            s.changed.set(0);
        }
        written
            .and_then(|()| self.write_state())
            .map_err(|e| param.error(format!("{} when updating keyfile", e.0)))
    }

    /// `update_auto_increment_key`, of a repair.
    pub fn update_auto_increment_key(&mut self, param: &mut MiCheck, record: &mut Record) -> HaResult<()> {
        let s = self.s.clone();
        let Some(key) = s.base.auto_key.checked_sub(1).filter(|&key| s.is_key_active(key)) else {
            return Ok(());
        };
        let _ = self.mi_extra(HaExtra::Keyread);
        let last = self.mi_rlast(record, key as u32, None);
        let _ = self.mi_extra(HaExtra::NoKeyread);
        match last {
            Ok(()) => {
                let auto = &s.state.auto_increment;
                auto.set(auto.get().max(s.retrieve_auto_increment(record)));
            }
            Err(HaError::END_OF_FILE) => {}
            Err(e) => return Err(param.error(format!("{} when reading last record", e.0))),
        }
        self.update_state_info(param, UPDATE_AUTO_INC)
    }

    /// `mi_drop_all_indexes`
    fn mi_drop_all_indexes(&mut self, param: &MiCheck, force: bool) {
        let s = self.s.clone();
        let state = &s.state;
        let kfile = s.kfile.read();
        let cache = s.key_cache.read();
        if !force && param.has(T_CREATE_MISSING_KEYS) {
            let has_pages = |i: usize| state.key_root[i].get() != HA_OFFSET_ERROR && !s.is_key_active(i);
            if !(0..s.base.keys).any(has_pages) {
                // The keys that are missing have no pages yet: the others stay.
                let _ = cache.flush_key_blocks(&kfile, FlushType::Keep);
                return;
            }
            state.key_map.set(0);
        }
        let _ = cache.flush_key_blocks(&kfile, FlushType::IgnoreChanged);
        state
            .key_root
            .iter()
            .chain(&state.key_del)
            .for_each(|page| page.set(HA_OFFSET_ERROR));
        self.state.key_file_length.set(s.base.keystart);
    }

    /// `mi_repair` (`by_sort` is false) and `mi_repair_by_sort`: the rows go into a new file, unless it is `T_QUICK`, and the keys are made anew.
    pub fn mi_repair(
        &mut self,
        thd: &mut Thd,
        param: &mut MiCheck,
        record: &mut Record,
        by_sort: bool,
    ) -> HaResult<()> {
        let s = self.s.clone();
        let quick = param.has(T_QUICK);
        param.testflag |= T_REP;
        if s.has_checksum {
            param.testflag |= T_CALC_CHECKSUM;
        }
        let start_records = self.state.records.get();
        let old_file = self.dfile.clone();
        let temp = format!("{}{DATA_TMP_EXT}", s.data_file_name.trim_end_matches(MI_NAME_DEXT));
        let mut options = OpenOptions::new();
        let options = options.read(true).write(true).create_new(true).mode(0o640);
        let mut result = Ok(());
        if !quick {
            match options.open(&temp) {
                Ok(file) => {
                    self.dfile = Arc::new(file);
                    s.state.dellink.set(HA_OFFSET_ERROR);
                }
                Err(_) => result = Err(param.error(format!("Can't create new tempfile: '{temp}'"))),
            }
        }
        let has_temp = !quick && result.is_ok();
        let mut start_recpos = 0;
        if result.is_ok() {
            result = ReadCache::new(old_file.clone()).and_then(|cache| {
                let mut sort = SortParam {
                    cache,
                    pos: 0,
                    max_pos: 0,
                    filepos: 0,
                    start_recpos: 0,
                    fix_datafile: !quick,
                    master: true,
                    calc_checksum: param.has(T_CALC_CHECKSUM),
                    key: 0,
                    record,
                    dupp: 0,
                };
                param.glob_crc = 0;
                self.update = HA_STATE_CHANGED | HA_STATE_ROW_CHANGED;
                let del = self.state.del.get();
                let made = if by_sort {
                    self.repair_by_sort(thd, param, &mut sort)
                } else {
                    self.repair_with_keycache(thd, param, &mut sort)
                };
                start_recpos = sort.start_recpos;
                made?;
                if quick && del + sort.dupp != self.state.del.get() {
                    let _ = param
                        .error("Couldn't fix table with quick recovery: Found wrong number of deleted records".into());
                    let _ = param.error("Run recovery again without -q".into());
                    param.retry_repair = true;
                    param.no_quick();
                    return Err(FAILED);
                }
                if param.has(T_SAFE_REPAIR) && self.state.records.get() + 1 < start_records {
                    self.state.records.set(start_records);
                    return Err(FAILED);
                }
                if param.has(T_CALC_CHECKSUM) {
                    self.state.checksum.set(param.glob_crc);
                }
                Ok(())
            });
        }
        if result.is_ok() {
            if !quick {
                s.state.version.set(crate::mi_create::now() as u32);
            }
            self.update_status_now();
        }
        let kfile = s.kfile.read();
        let flushed = s.key_cache.read().flush_key_blocks(&kfile, FlushType::Release);
        if result.is_ok() && (flushed.is_err() || kfile.file.set_len(self.state.key_file_length.get()).is_err()) {
            result = Err(param.error("Can't change size of indexfile".into()));
        }
        if result.is_ok() && has_temp {
            result = self.replace_data_file(&temp, param.has(T_BACKUP_DATA));
        }
        if let Err(e) = result {
            if !param.error_printed {
                let code = e.0;
                let _ = param.error(if by_sort {
                    format!("{code} when fixing table")
                } else {
                    format!("{code} for record at pos {start_recpos}")
                });
            }
            if has_temp {
                let _ = std::fs::remove_file(&temp);
                self.dfile = old_file;
            }
            // `mi_mark_crashed_on_repair`
            s.state.changed.insert((STATE_CRASHED | STATE_CRASHED_ON_REPAIR).into());
            self.update |= HA_STATE_CHANGED;
        }
        let changed = &s.state.changed;
        if !by_sort {
            changed.insert((STATE_NOT_OPTIMIZED_KEYS | STATE_NOT_SORTED_PAGES | STATE_NOT_ANALYZED).into());
        } else {
            if result.is_ok() && !param.has(T_CREATE_MISSING_KEYS) {
                changed.remove(STATE_NOT_OPTIMIZED_KEYS.into());
            }
            changed.insert(STATE_NOT_SORTED_PAGES.into());
        }
        result
    }

    /// `change_to_newfile`, `my_redel`
    fn replace_data_file(&mut self, temp: &str, backup: bool) -> HaResult<()> {
        let s = self.s.clone();
        if backup {
            let name = s.data_file_name.trim_end_matches(MI_NAME_DEXT);
            let kept = format!("{name}-{}.BAK", crate::mi_create::now());
            std::fs::rename(&s.data_file_name, kept).map_err(io_error)?;
        }
        std::fs::rename(temp, &s.data_file_name).map_err(io_error)?;
        self.dfile = mi_open_datafile(&s.data_file_name, s.read_only)?;
        Ok(())
    }

    fn begin_rows(&mut self) {
        let state = &self.state;
        for n in [&state.records, &state.del, &self.s.state.split, &state.empty] {
            n.set(0);
        }
    }

    fn repair_with_keycache(&mut self, thd: &mut Thd, param: &mut MiCheck, sort: &mut SortParam) -> HaResult<()> {
        let s = self.s.clone();
        self.begin_rows();
        if param.has(T_CREATE_MISSING_KEYS) {
            s.state.key_map.set(mi_get_mask_all_keys_active(s.base.keys));
        }
        self.mi_drop_all_indexes(param, true);
        while self.sort_get_next_record(thd, param, sort)? {
            if let Err(e) = self.writekeys(param, sort) {
                if e != HaError::FOUND_DUPP_KEY {
                    return Err(e);
                }
                let (key, old, new) = (self.errkey + 1, sort.start_recpos, self.dupp_key_pos);
                param.info(format!(
                    "Duplicate key {key:2} for record at {old:>10} against new record at {new:>10}"
                ));
                sort.dupp += 1;
                if param.testflag & (T_FORCE_UNIQUENESS | T_QUICK) == T_QUICK {
                    param.no_quick();
                    param.error_printed = true;
                    return Err(e);
                }
                continue;
            }
            self.sort_write_record(param, sort)?;
        }
        let end = if sort.fix_datafile { sort.filepos } else { sort.max_pos };
        self.state.data_file_length.set(end);
        Ok(())
    }

    /// `writekeys`
    fn writekeys(&mut self, param: &mut MiCheck, sort: &SortParam) -> HaResult<()> {
        let s = self.s.clone();
        let mut key = std::mem::take(&mut self.lastkey2);
        let mut keynr = 0;
        let result = (0..s.base.keys).filter(|&i| s.is_key_active(i)).try_for_each(|i| {
            keynr = i;
            if s.keyinfo[i].has(HA_FULLTEXT) {
                return self.ft_add(&s, i, &mut key, sort.record, sort.filepos);
            }
            let length = s.make_key(&s.keyinfo[i], &mut key, sort.record, sort.filepos);
            self.ck_insert(&s, i, &mut key, length)
        });
        if result == Err(HaError::FOUND_DUPP_KEY) {
            self.undo_keys(&s, &mut key, keynr, sort.record, sort.filepos, HaError::FOUND_DUPP_KEY);
        }
        if result.is_err() && sort.calc_checksum {
            param.glob_crc = param.glob_crc.wrapping_sub(self.checksum);
        }
        self.lastkey2 = key;
        result
    }

    fn repair_by_sort(&mut self, thd: &mut Thd, param: &mut MiCheck, sort: &mut SortParam) -> HaResult<()> {
        let s = self.s.clone();
        self.mi_drop_all_indexes(param, false);
        let mut key_map = s.state.key_map.get();
        if param.has(T_CREATE_MISSING_KEYS) {
            key_map = !key_map;
        }
        param.rec_per_key_part = s.state.rec_per_key_part.iter().map(Shared32::get).collect();
        // `MIN_SORT_BUFFER`
        let memory = param.sort_buffer_length.max(4096);
        let least = if s.options & HA_OPTION_PACK_RECORD != 0 {
            (s.base.min_pack_length + 1).max(s.base.min_block_length)
        } else {
            s.base.pack_reclength
        };
        let mut max_records = if param.has(T_CREATE_MISSING_KEYS) {
            self.state.records.get()
        } else {
            sort.cache.end_of_file / least as u64 + 1
        };
        let mut place = 0;
        for (i, keyinfo) in s.keyinfo.iter().enumerate() {
            let parts = place..place + keyinfo.stat_parts();
            place = parts.end;
            if key_map & 1 << i == 0 {
                continue;
            }
            sort.key = i;
            (sort.pos, sort.max_pos) = (0, 0);
            self.begin_rows();
            param.retry_repair = true;
            if !fits_sort_buffer(max_records, keyinfo.sort_length(s.base.rec_reflength), memory) {
                return Err(param.error("myisam_sort_buffer_size is too small".into()));
            }
            let mut keys = KeySort::new(&keyinfo.seg, memory);
            let mut key: KeyBuff = [0; MI_MAX_KEY_BUFF];
            // `sort_key_read`
            while self.sort_get_next_record(thd, param, sort)? {
                let length = s.make_key(keyinfo, &mut key, sort.record, sort.filepos);
                keys.push(thd, &key[..length + s.base.rec_reflength])?;
                self.sort_write_record(param, sort)?;
            }
            let mut writer = KeyWriter::new(keyinfo);
            keys.finish(thd, |thd, key| {
                killed(thd)?;
                self.sort_key_write(param, sort, &mut writer, key)
            })?;
            s.state.key_root[i].set(writer.flush_pending_blocks(self)?);
            param.retry_repair = false;
            sort.calc_checksum = false;
            max_records = self.state.records.get();
            if param.has(T_STATISTICS) {
                let notnull = (param.stats_method == IGNORE_NULLS).then_some(&writer.notnull);
                let records = self.state.records.get();
                update_key_parts(&mut param.rec_per_key_part[parts], &writer.unique, notnull, records);
            }
            s.state.key_map.set(s.state.key_map.get() | 1 << i);
            let end = if sort.fix_datafile { sort.filepos } else { sort.max_pos };
            self.state.data_file_length.set(end);
            if sort.fix_datafile {
                // The other keys are made from the new file.
                sort.cache = ReadCache::new(self.dfile.clone())?;
                sort.fix_datafile = false;
            }
        }
        Ok(())
    }

    /// `sort_get_next_record`: the next row that is whole; `false` at the end.
    fn sort_get_next_record(&mut self, thd: &Thd, param: &mut MiCheck, sort: &mut SortParam) -> HaResult<bool> {
        let s = self.s.clone();
        killed(thd)?;
        if s.options & HA_OPTION_PACK_RECORD != 0 {
            return self.next_dynamic_record(param, sort);
        }
        let pack_reclength = s.base.pack_reclength as u64;
        loop {
            let length = s.base.reclength;
            if sort.cache.read(&mut sort.record.buf[..length], sort.pos) < length {
                param.retry_repair = true;
                param.no_quick();
                return Ok(false);
            }
            sort.start_recpos = sort.pos;
            if !sort.fix_datafile {
                sort.filepos = sort.pos;
                s.state.split.add(1);
            }
            sort.pos += pack_reclength;
            sort.max_pos = sort.pos;
            if sort.record.buf[0] != 0 {
                if sort.calc_checksum {
                    self.checksum = s.calc_checksum(sort.record);
                    param.glob_crc = param.glob_crc.wrapping_add(self.checksum);
                }
                return Ok(true);
            }
            if !sort.fix_datafile {
                self.state.del.add(1);
                self.state.empty.add(pack_reclength);
            }
        }
    }

    /// The same of rows in blocks. After one that is broken each place where a block can begin is tried.
    fn next_dynamic_record(&mut self, param: &mut MiCheck, sort: &mut SortParam) -> HaResult<bool> {
        let s = self.s.clone();
        let align = MI_DYN_ALIGN_SIZE as u64;
        let mut pos = sort.pos;
        let mut searching = sort.fix_datafile && param.has(T_EXTEND);
        loop {
            if searching {
                pos = pos.next_multiple_of(align);
                param.no_quick();
                sort.start_recpos = pos;
            }
            match self.try_dynamic_record(param, sort, &mut pos, &mut searching) {
                Ok(None) => return Ok(false),
                Ok(Some(length)) => {
                    let packed = &self.rec_buff[REC_BUFF_OFFSET..REC_BUFF_OFFSET + length];
                    let at = sort.start_recpos;
                    if s.rec_unpack(sort.record, packed).is_ok() {
                        let crc = s.calc_checksum(sort.record);
                        let with_checksum = param.has(T_QUICK) && sort.calc_checksum && s.has_checksum;
                        if s.rec_check(sort.record, packed, crc, with_checksum) {
                            if sort.calc_checksum {
                                self.checksum = crc;
                                param.glob_crc = param.glob_crc.wrapping_add(crc);
                            }
                            return Ok(true);
                        }
                        param.info(format!("Found wrong packed record at {at}"));
                    } else if !searching {
                        param.info(format!("Key {} - Found wrong stored record at {at}", sort.key + 1));
                    }
                }
                Err(HaError::WRONG_IN_RECORD) => {}
                Err(e) => return Err(e),
            }
            sort.start_recpos += align;
            pos = sort.start_recpos;
            searching = true;
        }
    }

    /// Reads the next row from `pos` on into `rec_buff` and gives its length; `None` at the end of the file, `WRONG_IN_RECORD` if it breaks off.
    fn try_dynamic_record(
        &mut self,
        param: &mut MiCheck,
        sort: &mut SortParam,
        pos: &mut u64,
        searching: &mut bool,
    ) -> HaResult<Option<usize>> {
        const WRONG: HaError = HaError::WRONG_IN_RECORD;
        let s = self.s.clone();
        let align = MI_DYN_ALIGN_SIZE as u64;
        let end = sort.cache.end_of_file;
        let file_length = self.state.data_file_length.get();
        let mut block = BlockInfo::default();
        let (mut found, mut left, mut to, mut length) = (false, 1, REC_BUFF_OFFSET, 0);
        while left > 0 {
            sort.max_pos = sort.max_pos.max(*pos);
            if *pos & (align - 1) != 0 {
                param.info(format!("Wrong aligned block at {pos}"));
                if *searching {
                    return Err(WRONG);
                }
            }
            if !sort.cache.head(&mut block, *pos) {
                if found {
                    param.info(format!("Can't read whole record at {} (errno: 0)", sort.start_recpos));
                    return Err(WRONG);
                }
                return Ok(None);
            }
            if *searching && !sort.fix_datafile {
                param.error_printed = true;
                param.retry_repair = true;
                param.no_quick();
                return Err(FAILED);
            }
            let kind = block.decode(*pos);
            let impossible = block.rec_len < s.base.min_pack_length || block.rec_len > s.base.max_pack_length;
            if kind & BLOCK_ERROR != 0 || (kind & BLOCK_FIRST != 0 && impossible) {
                if kind & BLOCK_ERROR != 0 || !*searching {
                    let [a, b, c, ..] = block.header;
                    param.info(format!("Wrong bytesec: {a:3}-{b:3}-{c:3} at {pos:>10}; Skipped"));
                }
                if found {
                    return Err(WRONG);
                }
                *searching = true;
                block.second_read = false;
                // `MI_MAX_DYN_HEADER_BYTE`: what a block can begin with.
                let steps = (1..5).map(|i| i * MI_DYN_ALIGN_SIZE);
                let step = steps
                    .into_iter()
                    .find(|&i| i >= 20 || (1..=13).contains(&block.header[i]));
                *pos += step.unwrap_or(20) as u64;
                sort.start_recpos = *pos;
                continue;
            }
            let whole = block.block_len + block.filepos.wrapping_sub(*pos) as usize;
            let bad = if kind & BLOCK_DELETED != 0 {
                let outside = |link| link != HA_OFFSET_ERROR && link >= file_length;
                if whole < s.base.min_block_length {
                    Some(format!(
                        "Deleted block with impossible length {} at {pos}",
                        block.block_len
                    ))
                } else if outside(block.next_filepos) || outside(block.prev_filepos) {
                    Some(format!("Delete link points outside datafile at {pos}"))
                } else {
                    None
                }
            } else if whole < s.base.min_block_length
                || block.block_len > s.base.max_pack_length.saturating_add(MI_SPLIT_LENGTH)
            {
                Some(format!("Found block with impossible length {whole} at {pos}; Skipped"))
            } else {
                None
            };
            if let Some(text) = bad {
                if !*searching {
                    param.info(text);
                }
                if found {
                    return Err(WRONG);
                }
                *searching = true;
                *pos += align;
                sort.start_recpos = *pos;
                block.second_read = false;
                continue;
            }
            if kind & (BLOCK_DELETED | BLOCK_SYNC_ERROR) != 0 {
                if !sort.fix_datafile && kind & BLOCK_DELETED != 0 {
                    self.state.empty.add(block.block_len as u64);
                    self.state.del.add(1);
                    s.state.split.add(1);
                }
                if found {
                    return Err(WRONG);
                }
                if *searching {
                    *pos += align;
                    sort.start_recpos = *pos;
                } else {
                    *pos = block.filepos + block.block_len as u64;
                }
                block.second_read = false;
                continue;
            }
            if !sort.fix_datafile {
                s.state.split.add(1);
            }
            if !found {
                found = true;
                length = block.rec_len;
                left = length;
                sort.start_recpos = *pos;
                if !sort.fix_datafile {
                    sort.filepos = *pos;
                }
                let extend = sort.fix_datafile && param.has(T_EXTEND);
                sort.pos = block.filepos + if extend { 1 } else { block.block_len as u64 };
                self.alloc_rec_buff(length);
            }
            let start = sort.start_recpos;
            let wrong = if left < block.data_len || block.data_len == 0 {
                Some(format!("Found block with too small length at {start}; Skipped"))
            } else if block.filepos + block.data_len as u64 > end {
                Some(format!("Found block that points outside data file at {start}"))
            } else {
                None
            };
            if let Some(text) = wrong {
                param.info(text);
                return Err(WRONG);
            }
            sort.cache
                .read(&mut self.rec_buff[to..to + block.data_len], block.filepos);
            to += block.data_len;
            left -= block.data_len;
            *pos = block.next_filepos;
            if left == 0 {
                break;
            }
            if *pos == HA_OFFSET_ERROR {
                param.info(format!("Wrong block with wrong total length starting at {start}"));
                return Err(WRONG);
            }
            if *pos + MI_BLOCK_INFO_HEADER_LENGTH as u64 > end {
                param.info(format!(
                    "Found link that points at {pos} (outside data file) at {start}"
                ));
                return Err(WRONG);
            }
        }
        Ok(Some(length))
    }

    /// `sort_write_record`
    fn sort_write_record(&mut self, param: &mut MiCheck, sort: &mut SortParam) -> HaResult<()> {
        let s = self.s.clone();
        if sort.fix_datafile {
            let written = if s.options & HA_OPTION_PACK_RECORD != 0 {
                self.checksum = s.calc_checksum(sort.record);
                self.append_dynamic_record(&s, sort.record, &mut sort.filepos)
            } else {
                let mut row = sort.record.buf[..s.base.reclength].to_vec();
                row.resize(s.base.pack_reclength, 0);
                let written = self.file_write(&row, sort.filepos);
                sort.filepos += row.len() as u64;
                s.state.split.add(1);
                written
            };
            written.map_err(|e| param.error(format!("{} when writing to datafile", e.0)))?;
        }
        if sort.master {
            self.state.records.add(1);
        }
        Ok(())
    }

    /// `sort_key_write`: a key that two rows have takes the later one out.
    fn sort_key_write(
        &mut self,
        param: &mut MiCheck,
        sort: &mut SortParam,
        writer: &mut KeyWriter,
        key: &[u8],
    ) -> HaResult<()> {
        let s = self.s.clone();
        let segs = &writer.keyinfo.seg;
        let last = writer.blocks[0].inited.then_some(&writer.blocks[0].lastkey[..]);
        let twice = last.is_some_and(|last| {
            writer.keyinfo.has(HA_NOSAME)
                && ha_key_cmp(segs, last, key, USE_WHOLE_KEY, SEARCH_FIND | SEARCH_UPDATE) == 0
        });
        count_parts(
            param.stats_method,
            segs,
            last,
            key,
            &mut writer.unique,
            &mut writer.notnull,
        );
        if !twice {
            return writer.insert(self, 0, key, HA_OFFSET_ERROR);
        }
        sort.dupp += 1;
        let row_of = |key: &[u8]| s.dpos(key, writer.keyinfo.key_length(key));
        let (row, other) = (row_of(key), row_of(last.unwrap_or(key)));
        self.lastpos = row;
        param.warning(format!(
            "Duplicate key for record at {row:>10} against record at {other:>10}"
        ));
        param.no_quick();
        self.sort_delete_record(param, sort)
    }

    /// `sort_delete_record`
    fn sort_delete_record(&mut self, param: &mut MiCheck, sort: &mut SortParam) -> HaResult<()> {
        let s = self.s.clone();
        if param.testflag & (T_FORCE_UNIQUENESS | T_QUICK) == T_QUICK {
            let text = "Quick-recover aborted; Run recovery without switch -q or with switch -qq";
            return Err(param.error(text.into()));
        }
        let row = self.lastpos;
        if sort.key > 0 || s.has_checksum {
            self.state
                .data_file_length
                .set(self.state.data_file_length.get().max(sort.filepos));
            if self.mi_rrnd(sort.record, row).is_err() {
                return Err(param.error("Can't read record to be removed".into()));
            }
            let mut key = std::mem::take(&mut self.lastkey2);
            for i in (0..sort.key).filter(|&i| s.is_key_active(i)) {
                let length = s.make_key(&s.keyinfo[i], &mut key, sort.record, row);
                if self.ck_delete(&s, i, &mut key, length).is_err() {
                    return Err(param.error(format!("Can't delete key {} from record to be removed", i + 1)));
                }
            }
            self.lastkey2 = key;
            if param.has(T_CALC_CHECKSUM) {
                param.glob_crc = param.glob_crc.wrapping_sub(s.calc_checksum(sort.record));
            }
        }
        self.lastpos = row;
        if s.options & HA_OPTION_PACK_RECORD != 0 {
            self.delete_dynamic_record(&s, row, false)?;
        } else {
            self.delete_static_record(&s)?;
        }
        self.state.records.sub(1);
        Ok(())
    }

    /// `mi_sort_index`: the pages of each tree stand one behind the other in a new file.
    pub fn mi_sort_index(&mut self, param: &mut MiCheck) -> HaResult<()> {
        let s = self.s.clone();
        if s.keyinfo.iter().any(|key| key.key_alg == HA_KEY_ALG_RTREE) {
            return Ok(());
        }
        let temp = format!("{}{INDEX_TMP_EXT}", s.unique_file_name.trim_end_matches(MI_NAME_IEXT));
        let mut options = OpenOptions::new();
        let options = options.read(true).write(true).create_new(true).mode(0o640);
        let Ok(file) = options.open(&temp) else {
            return Err(param.error(format!("Can't create new tempfile: '{temp}'")));
        };
        let mut new_pos = s.base.keystart;
        let mut roots = vec![HA_OFFSET_ERROR; s.base.keys];
        let mut head = vec![0; s.base.keystart as usize];
        let sorted = s.kfile.read().file.read_exact_at(&mut head, 0).map_err(io_error);
        let sorted = sorted
            .and_then(|()| file.write_all_at(&head, 0).map_err(io_error))
            .and_then(|()| {
                for (i, keyinfo) in s.keyinfo.iter().enumerate() {
                    let root = s.state.key_root[i].get();
                    if s.is_key_active(i) && root != HA_OFFSET_ERROR {
                        roots[i] = new_pos;
                        self.sort_one_index(param, keyinfo, root, &file, &mut new_pos)?;
                    }
                }
                std::fs::rename(&temp, &s.unique_file_name).map_err(io_error)
            });
        if sorted.is_err() {
            let _ = std::fs::remove_file(&temp);
            return sorted;
        }
        let mut kfile = s.kfile.write();
        let _ = s.key_cache.read().flush_key_blocks(&kfile, FlushType::IgnoreChanged);
        *kfile = crate::mf_keycache::KeyFile::new(file);
        drop(kfile);
        s.state.version.set(crate::mi_create::now() as u32);
        self.state.key_file_length.set(new_pos);
        self.update = HA_STATE_CHANGED | HA_STATE_ROW_CHANGED;
        s.state
            .key_root
            .iter()
            .zip(roots)
            .for_each(|(root, page)| root.set(page));
        s.state.key_del.iter().for_each(|page| page.set(HA_OFFSET_ERROR));
        s.state.changed.remove(STATE_NOT_SORTED_PAGES.into());
        Ok(())
    }

    /// `sort_one_index`
    fn sort_one_index(
        &mut self,
        param: &mut MiCheck,
        keyinfo: &MiKeydef,
        page: u64,
        file: &File,
        new_pos: &mut u64,
    ) -> HaResult<()> {
        let s = self.s.clone();
        let here = *new_pos;
        *new_pos += keyinfo.block_length as u64;
        let mut buff = self.take_page_buff(keyinfo);
        if self.fetch_keypage(&s, keyinfo, page, &mut buff).is_err() {
            return Err(param.error(format!("Can't read key block from filepos: {page}")));
        }
        let nod_flag = s.test_if_nod(&buff);
        let used = mi_getint(&buff);
        if nod_flag != 0 || keyinfo.has(HA_FULLTEXT) {
            let mut keypos = 2 + nod_flag;
            let mut key: KeyBuff = [0; MI_MAX_KEY_BUFF];
            loop {
                if nod_flag != 0 {
                    let next = kpos(nod_flag, &buff, keypos);
                    s.kpointer(&mut buff[keypos - nod_flag..], *new_pos);
                    self.sort_one_index(param, keyinfo, next, file, new_pos)?;
                }
                if keypos >= used {
                    break;
                }
                let Some(length) = keyinfo.get_key(nod_flag, &buff, &mut keypos, &mut key) else {
                    break;
                };
                if keyinfo.has(HA_FULLTEXT) {
                    let mut off = 0;
                    off += get_key_length(&key, &mut off);
                    if crate::mi_write::ft_sint_korr(&key[off..]) < 0 {
                        let next = s.dpos(&key, length);
                        let behind = keypos - nod_flag;
                        s.dpointer(&mut buff[behind - s.base.rec_reflength..behind], *new_pos);
                        self.sort_one_index(param, &s.ft2_keyinfo, next, file, new_pos)?;
                    }
                }
            }
        }
        buff[used..keyinfo.block_length].fill(0);
        let written = file.write_all_at(&buff[..keyinfo.block_length], here);
        self.page_buffs.push(buff);
        written.map_err(|e| param.error(format!("Can't write indexblock, error: {}", io_error(e).0)))
    }
}

/// What `chk_data_link` adds up.
#[derive(Default)]
struct Totals {
    used: u64,
    empty: u64,
    del_length: u64,
    del_blocks: u64,
    splits: u64,
}

/// Writes the keys of an index in their order into full pages.
struct KeyWriter<'a> {
    keyinfo: &'a MiKeydef,
    blocks: Vec<KeyBlock>,
    unique: Counts,
    notnull: Counts,
}

impl KeyWriter<'_> {
    fn new(keyinfo: &MiKeydef) -> KeyWriter<'_> {
        let block = || KeyBlock {
            buff: vec![0; keyinfo.block_length + 2 * MI_MAX_KEY_BUFF],
            end_pos: 0,
            lastkey: [0; MI_MAX_KEY_BUFF],
            last_length: 0,
            inited: false,
        };
        KeyWriter {
            keyinfo,
            blocks: (0..=SORT_KEY_BLOCKS).map(|_| block()).collect(),
            unique: Counts::default(),
            notnull: Counts::default(),
        }
    }

    /// A page of this level is full, or the last one.
    fn write_page(&mut self, info: &mut MiInfo, level: usize, length: usize) -> HaResult<u64> {
        let s = info.s.clone();
        let block_length = self.keyinfo.block_length;
        let buff = &mut self.blocks[level].buff;
        buff[length..block_length].fill(0);
        let end = info.state.key_file_length.get();
        let page = info.new_page(&s, self.keyinfo)?;
        if info.state.key_file_length.get() == end {
            info.write_keypage(&s, self.keyinfo, page, buff)?;
        } else {
            s.kfile
                .read()
                .file
                .write_all_at(&buff[..block_length], page)
                .map_err(io_error)?;
        }
        Ok(page)
    }

    /// `sort_insert_key`; `prev_block` is the page before the key, one level down.
    fn insert(&mut self, info: &mut MiInfo, level: usize, key: &[u8], prev_block: u64) -> HaResult<()> {
        let s = info.s.clone();
        let keyinfo = self.keyinfo;
        let nod_flag = if level == 0 { 0 } else { s.base.key_reflength };
        if level == SORT_KEY_BLOCKS {
            return Err(FAILED);
        }
        let block = &mut self.blocks[level];
        let is_new = !block.inited;
        if is_new {
            block.inited = true;
            block.end_pos = 2;
        }
        let mut a_length = if is_new { 2 + nod_flag } else { mi_getint(&block.buff) };
        if nod_flag != 0 {
            s.kpointer(&mut block.buff[block.end_pos..], prev_block);
        }
        let last = (!is_new).then_some(&block.lastkey[..]);
        let mut s_temp = KeyParam::default();
        let t_length = keyinfo.pack_key(nod_flag, None, last, key, &mut s_temp) as usize;
        keyinfo.store_key(&mut block.buff[block.end_pos + nod_flag..], key, last, &mut s_temp);
        a_length += t_length;
        mi_putint(&mut block.buff, a_length, nod_flag);
        block.end_pos += t_length;
        if a_length <= keyinfo.block_length {
            let length = keyinfo.key_length(key);
            block.lastkey[..length].copy_from_slice(&key[..length]);
            block.last_length = a_length - t_length;
            return Ok(());
        }
        // The page is full without this key: the one before it goes up.
        let length = block.last_length;
        mi_putint(&mut block.buff, length, nod_flag);
        let lastkey = block.lastkey;
        let page = self.write_page(info, level, length)?;
        self.insert(info, level + 1, &lastkey, page)?;
        self.blocks[level].inited = false;
        self.insert(info, level, key, prev_block)
    }

    /// `flush_pending_blocks`: the last pages of all levels; gives the root.
    fn flush_pending_blocks(&mut self, info: &mut MiInfo) -> HaResult<u64> {
        let s = info.s.clone();
        let mut page = HA_OFFSET_ERROR;
        for level in 0..SORT_KEY_BLOCKS {
            let block = &mut self.blocks[level];
            if !block.inited {
                break;
            }
            block.inited = false;
            if level > 0 {
                s.kpointer(&mut block.buff[block.end_pos..], page);
            }
            let length = mi_getint(&block.buff);
            page = self.write_page(info, level, length)?;
        }
        Ok(page)
    }
}
