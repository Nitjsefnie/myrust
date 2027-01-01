// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/myisam/mi_dynrec.cc.

//! Rows of different length. A row stands in one block or in several, each with a head that says how long it is and where the next one
//! stands; deleted blocks are linked with each other in both directions.

use crate::myisamdef::*;
use errors::HaError;
use handler::*;
use std::fs::File;
use std::os::unix::fs::FileExt;

pub const MI_MIN_BLOCK_LENGTH: usize = 20;
pub const MI_EXTEND_BLOCK_LENGTH: usize = 20;
pub const MI_SPLIT_LENGTH: usize = (MI_EXTEND_BLOCK_LENGTH + 4) * 2;
pub const MI_MAX_DYN_BLOCK_HEADER: usize = 20;
pub const MI_BLOCK_INFO_HEADER_LENGTH: usize = 20;
pub const MI_DYN_DELETE_BLOCK_HEADER: usize = 20;
pub const MI_DYN_MAX_BLOCK_LENGTH: usize = (1 << 24) - 4;
pub const MI_DYN_ALIGN_SIZE: usize = 4;
pub const MI_MAX_BLOCK_LENGTH: usize = ((1 << 24) - 1) & !(MI_DYN_ALIGN_SIZE - 1);

/// Room before a packed row for the head of its block (`ALIGN_SIZE(MI_MAX_DYN_BLOCK_HEADER)`).
pub const REC_BUFF_OFFSET: usize = 24;
/// And behind it for that of the block that is left over.
pub const REC_BUFF_MARGIN: usize = MI_SPLIT_LENGTH + MI_DYN_DELETE_BLOCK_HEADER + 1;

pub const BLOCK_FIRST: u32 = 1;
pub const BLOCK_LAST: u32 = 2;
pub const BLOCK_DELETED: u32 = 4;
pub const BLOCK_ERROR: u32 = 8;
pub const BLOCK_SYNC_ERROR: u32 = 16;
pub const BLOCK_FATAL_ERROR: u32 = 32;
const BLOCK_BAD: u32 = BLOCK_DELETED | BLOCK_ERROR | BLOCK_SYNC_ERROR | BLOCK_FATAL_ERROR;

/// `_mi_calc_blob_length`, `uint2korr`: a length as a record has it, the lowest byte first.
#[inline]
pub fn blob_length(bytes: &[u8]) -> usize {
    bytes.iter().rev().fold(0, |n, &b| n << 8 | usize::from(b))
}

/// `HA_VARCHAR_PACKLENGTH`
#[inline]
pub fn varchar_pack_length(length: usize) -> usize {
    if length < 256 { 1 } else { 2 }
}

/// `MI_BLOCK_INFO`
#[derive(Clone, Debug, Default)]
pub struct BlockInfo {
    pub header: [u8; MI_BLOCK_INFO_HEADER_LENGTH],
    /// The whole row, this block's part of it, and the block.
    pub rec_len: usize,
    pub data_len: usize,
    pub block_len: usize,
    /// Where the data stands; of a deleted block where it begins.
    pub filepos: u64,
    pub next_filepos: u64,
    pub prev_filepos: u64,
    /// The row has begun in another block.
    pub second_read: bool,
}

impl BlockInfo {
    /// `_mi_get_block_info`
    pub fn read(&mut self, file: &File, filepos: u64) -> u32 {
        match file.read_exact_at(&mut self.header, filepos) {
            Ok(()) => self.decode(filepos),
            Err(_) => BLOCK_ERROR,
        }
    }

    /// The same of a head that has been read.
    pub fn decode(&mut self, filepos: u64) -> u32 {
        let header = self.header;
        let kind = header[0];
        let begins = kind <= 6 || kind == 13;
        let result = if begins == self.second_read {
            BLOCK_SYNC_ERROR
        } else {
            0
        };
        self.next_filepos = HA_OFFSET_ERROR;
        let n = |from: usize, length: usize| mi_korr(&header[from..from + length]) as usize;
        let pos = |from: usize| mi_korr(&header[from..from + 8]);
        let head_length;
        let flags = match kind {
            0 => {
                self.block_len = n(1, 3);
                if self.block_len < MI_MIN_BLOCK_LENGTH || self.block_len & (MI_DYN_ALIGN_SIZE - 1) != 0 {
                    return BLOCK_ERROR;
                }
                (self.filepos, self.next_filepos, self.prev_filepos) = (filepos, pos(4), pos(12));
                return result | BLOCK_DELETED;
            }
            1 | 2 | 3 | 4 | 7..=10 => {
                // The length has two or three bytes; the kinds 3, 4, 9 and 10 have bytes to spare.
                let wide = usize::from(kind % 2 == 0);
                self.data_len = n(1, 2 + wide);
                let spare = matches!(kind, 3 | 4 | 9 | 10);
                self.block_len = self.data_len + if spare { usize::from(header[3 + wide]) } else { 0 };
                head_length = 3 + wide + usize::from(spare);
                if kind < 7 {
                    self.rec_len = self.data_len;
                    BLOCK_FIRST | BLOCK_LAST
                } else {
                    BLOCK_LAST
                }
            }
            5 | 6 | 13 => {
                let (rec, block) = match kind {
                    5 => (2, 2),
                    6 => (3, 3),
                    _ => (4, 3),
                };
                self.rec_len = n(1, rec);
                self.data_len = n(1 + rec, block);
                self.block_len = self.data_len;
                self.next_filepos = pos(1 + rec + block);
                self.second_read = true;
                head_length = 1 + rec + block + 8;
                BLOCK_FIRST
            }
            11 | 12 => {
                let length = usize::from(kind) - 9;
                self.data_len = n(1, length);
                self.block_len = self.data_len;
                self.next_filepos = pos(1 + length);
                self.second_read = true;
                head_length = 1 + length + 8;
                0
            }
            _ => return BLOCK_ERROR,
        };
        self.filepos = filepos + head_length as u64;
        result | flags
    }
}

impl MiInfo {
    /// Room in `rec_buff` for a row of this length (`mi_alloc_rec_buff`).
    pub fn alloc_rec_buff(&mut self, length: usize) {
        let length = REC_BUFF_OFFSET + length + REC_BUFF_MARGIN;
        if self.rec_buff.len() < length {
            self.rec_buff.resize(length, 0);
        }
    }

    /// `_mi_write_dynamic_record`, `_mi_write_blob_record`
    pub fn write_dynamic_record(&mut self, s: &MyisamShare, record: &Record) -> HaResult<()> {
        let length = self.pack_into_buff(s, record);
        let mut buff = std::mem::take(&mut self.rec_buff);
        let result = self.write_packed(s, &mut buff, length);
        self.rec_buff = buff;
        result
    }

    /// The packed row in `rec_buff`, and its length.
    fn pack_into_buff(&mut self, s: &MyisamShare, record: &Record) -> usize {
        let blobs: usize = s
            .rec
            .iter()
            .filter(|r| r.field_type == EnFieldtype::Blob)
            .map(|r| record.blobs[r.blob].len())
            .sum();
        self.alloc_rec_buff(s.base.pack_reclength + blobs);
        let checksum = self.checksum;
        s.rec_pack(&mut self.rec_buff[REC_BUFF_OFFSET..], record, checksum)
    }

    /// `_mi_update_dynamic_record`, `_mi_update_blob_record`
    pub fn update_dynamic_record(&mut self, s: &MyisamShare, pos: u64, record: &Record) -> HaResult<()> {
        let length = self.pack_into_buff(s, record);
        let mut buff = std::mem::take(&mut self.rec_buff);
        let result = self.update_packed(s, pos, &mut buff, length);
        self.rec_buff = buff;
        result
    }

    /// Whether the rows with `length` more bytes fit into the file, with the holes.
    fn has_room(&self, s: &MyisamShare, length: u64) -> bool {
        let state = &self.state;
        let header = MI_MAX_DYN_BLOCK_HEADER as u64;
        let end = s.base.max_data_file_length.wrapping_sub(state.data_file_length.get());
        let free = (end.wrapping_add(state.empty.get())).wrapping_sub(state.del.get().wrapping_mul(header));
        free >= length + header
    }

    /// `write_dynamic_record`: the row stands in `buff` behind `REC_BUFF_OFFSET` bytes.
    fn write_packed(&mut self, s: &MyisamShare, buff: &mut [u8], mut reclength: usize) -> HaResult<()> {
        let header = MI_MAX_DYN_BLOCK_HEADER as u64;
        let end = s
            .base
            .max_data_file_length
            .wrapping_sub(self.state.data_file_length.get());
        if end < reclength as u64 + header && !self.has_room(s, reclength as u64) {
            return Err(HaError::RECORD_FILE_FULL);
        }
        let (mut record, mut flag) = (REC_BUFF_OFFSET, 0);
        loop {
            let (filepos, length) = self.find_writepos(s, reclength)?;
            let next = if self.append_insert_at_end {
                HA_OFFSET_ERROR
            } else {
                s.state.dellink.get()
            };
            self.write_part_record(s, filepos, length, next, buff, &mut record, &mut reclength, &mut flag)?;
            if reclength == 0 {
                return Ok(());
            }
        }
    }

    /// The dynamic rows of `sort_write_record`: behind the last one of a new file, which ends at `filepos`.
    pub fn append_dynamic_record(&mut self, s: &MyisamShare, record: &Record, filepos: &mut u64) -> HaResult<()> {
        let mut reclength = self.pack_into_buff(s, record);
        let mut buff = std::mem::take(&mut self.rec_buff);
        let (mut from, mut flag) = (REC_BUFF_OFFSET, 0);
        let mut result = Ok(());
        while reclength > 0 && result.is_ok() {
            let length = (reclength + 3 + usize::from(reclength >= 65520 - 3)).max(s.base.min_block_length);
            let length = length.next_multiple_of(MI_DYN_ALIGN_SIZE).min(MI_MAX_BLOCK_LENGTH);
            let next = *filepos + length as u64;
            result = self.write_part_record(
                s,
                *filepos,
                length,
                next,
                &mut buff,
                &mut from,
                &mut reclength,
                &mut flag,
            );
            *filepos = next;
            s.state.split.add(1);
        }
        self.rec_buff = buff;
        result
    }

    /// `_mi_find_writepos`: the last hole, or a new block at the end.
    fn find_writepos(&mut self, s: &MyisamShare, reclength: usize) -> HaResult<(u64, usize)> {
        let state = &self.state;
        let dellink = s.state.dellink.get();
        if dellink != HA_OFFSET_ERROR && !self.append_insert_at_end {
            let mut block = BlockInfo::default();
            if block.read(&self.dfile, dellink) & BLOCK_DELETED == 0 {
                return Err(HaError::WRONG_IN_RECORD);
            }
            s.state.dellink.set(block.next_filepos);
            state.del.sub(1);
            state.empty.sub(block.block_len as u64);
            return Ok((dellink, block.block_len));
        }
        let filepos = state.data_file_length.get();
        let mut length = reclength + 3 + usize::from(reclength >= 65520 - 3);
        length = if length < s.base.min_block_length {
            s.base.min_block_length
        } else {
            length.next_multiple_of(MI_DYN_ALIGN_SIZE)
        };
        if filepos > s.base.max_data_file_length.wrapping_sub(length as u64) {
            return Err(HaError::RECORD_FILE_FULL);
        }
        length = length.min(MI_MAX_BLOCK_LENGTH);
        state.data_file_length.add(length as u64);
        s.state.split.add(1);
        Ok((filepos, length))
    }

    /// `unlink_deleted_block`
    fn unlink_deleted_block(&mut self, s: &MyisamShare, block: &BlockInfo) -> HaResult<()> {
        if block.filepos == s.state.dellink.get() {
            s.state.dellink.set(block.next_filepos);
        } else {
            let mut other = BlockInfo::default();
            if other.read(&self.dfile, block.prev_filepos) & BLOCK_DELETED == 0 {
                return Err(HaError::WRONG_IN_RECORD);
            }
            self.file_write(&block.next_filepos.to_be_bytes(), block.prev_filepos + 4)?;
            if block.next_filepos != HA_OFFSET_ERROR {
                if other.read(&self.dfile, block.next_filepos) & BLOCK_DELETED == 0 {
                    return Err(HaError::WRONG_IN_RECORD);
                }
                self.file_write(&block.prev_filepos.to_be_bytes(), block.next_filepos + 12)?;
            }
        }
        self.state.del.sub(1);
        self.state.empty.sub(block.block_len as u64);
        s.state.split.sub(1);
        // A scan that goes on does not meet it.
        if self.nextpos == block.filepos {
            self.nextpos += block.block_len as u64;
        }
        Ok(())
    }

    /// `update_backward_delete_link`
    fn update_backward_delete_link(&self, delete_block: u64, filepos: u64) -> HaResult<()> {
        if delete_block == HA_OFFSET_ERROR {
            return Ok(());
        }
        if BlockInfo::default().read(&self.dfile, delete_block) & BLOCK_DELETED == 0 {
            return Err(HaError::WRONG_IN_RECORD);
        }
        self.file_write(&filepos.to_be_bytes(), delete_block + 12)
    }

    /// `_mi_delete_dynamic_record`, `delete_dynamic_record`: all blocks of the row from `filepos` on.
    pub fn delete_dynamic_record(&mut self, s: &MyisamShare, mut filepos: u64, second_read: bool) -> HaResult<()> {
        let mut result = self.update_backward_delete_link(s.state.dellink.get(), filepos);
        let mut block = BlockInfo {
            second_read,
            ..BlockInfo::default()
        };
        loop {
            let kind = block.read(&self.dfile, filepos);
            let mut length = (block.filepos.wrapping_sub(filepos)) as usize + block.block_len;
            if kind & BLOCK_BAD != 0 || length < MI_MIN_BLOCK_LENGTH {
                return Err(HaError::WRONG_IN_RECORD);
            }
            // With a hole behind it it becomes one.
            let mut next = BlockInfo::default();
            let is_deleted = next.read(&self.dfile, filepos + length as u64) & BLOCK_DELETED != 0;
            let joined = is_deleted && next.block_len + length < MI_DYN_MAX_BLOCK_LENGTH;
            if joined {
                length += next.block_len;
            }
            let last = kind & BLOCK_LAST != 0;
            let mut header = [0; MI_DYN_DELETE_BLOCK_HEADER];
            mi_store(&mut header[1..4], length as u64);
            mi_store(&mut header[4..12], s.state.dellink.get());
            mi_store(
                &mut header[12..],
                if last { HA_OFFSET_ERROR } else { block.next_filepos },
            );
            self.file_write(&header, filepos)?;
            s.state.dellink.set(filepos);
            self.state.del.add(1);
            self.state.empty.add(length as u64);
            filepos = block.next_filepos;
            if joined && let Err(e) = self.unlink_deleted_block(s, &next) {
                result = Err(e);
            }
            if last {
                return result;
            }
        }
    }

    /// `_mi_write_part_record`: as much of the row as the block takes. What is left of a long block becomes a hole.
    #[allow(clippy::too_many_arguments)]
    fn write_part_record(
        &mut self,
        s: &MyisamShare,
        filepos: u64,
        mut length: usize,
        mut next_filepos: u64,
        buff: &mut [u8],
        record: &mut usize,
        reclength: &mut usize,
        flag: &mut u8,
    ) -> HaResult<()> {
        let mut temp = [0; MI_SPLIT_LENGTH + MI_DYN_DELETE_BLOCK_HEADER];
        let (mut res_length, mut extra_length) = (0, 0);
        if length > *reclength + MI_SPLIT_LENGTH {
            res_length = (length - *reclength - MI_EXTEND_BLOCK_LENGTH).next_multiple_of(MI_DYN_ALIGN_SIZE);
            length -= res_length;
        }
        let long = usize::from(!(length < 65520 && *reclength < 65520));
        let wide = 2 + long;
        let head_length;
        let mut head = |parts: &[(u64, usize)]| {
            let mut pos = 1;
            for &(n, bytes) in parts {
                mi_store(&mut temp[pos..pos + bytes], n);
                pos += bytes;
            }
            pos
        };
        let whole = *reclength as u64;
        let kind;
        if length == *reclength + 3 + long {
            // The row, or its rest, fills the block.
            kind = 1 + *flag + long as u8;
            head_length = head(&[(whole, wide)]);
        } else if length - long < *reclength + 4 {
            // It goes on in another block.
            if next_filepos == HA_OFFSET_ERROR {
                let dellink = s.state.dellink.get();
                next_filepos = if dellink != HA_OFFSET_ERROR && !self.append_insert_at_end {
                    dellink
                } else {
                    self.state.data_file_length.get()
                };
            }
            if *flag != 0 {
                kind = 11 + long as u8;
                let here = length - (3 + 8 + long);
                head_length = head(&[(here as u64, wide), (next_filepos, 8)]);
            } else if *reclength > MI_MAX_BLOCK_LENGTH {
                kind = 13;
                head_length = head(&[(whole, 4), (length as u64 - 16, 3), (next_filepos, 8)]);
            } else {
                kind = 5 + long as u8;
                let here = length - (5 + 8 + long * 2);
                head_length = head(&[(whole, wide), (here as u64, wide), (next_filepos, 8)]);
            }
        } else {
            // A few bytes are left over.
            kind = 3 + *flag + long as u8;
            extra_length = length - *reclength - (4 + long);
            head_length = head(&[(whole, wide), (extra_length as u64, 1)]);
            length = *reclength + head_length;
        }
        temp[0] = kind;
        let mut record_end = *record + length - head_length;
        let del_length = if res_length > 0 { MI_DYN_DELETE_BLOCK_HEADER } else { 0 };
        let begin = *record - head_length;
        buff[begin..*record].copy_from_slice(&temp[..head_length]);
        // What the next block takes of the row is written over for now.
        let behind = extra_length + del_length;
        temp[..behind].copy_from_slice(&buff[record_end..record_end + behind]);
        buff[record_end..record_end + extra_length].fill(0);
        let mut next_delete_block = HA_OFFSET_ERROR;
        let hole = filepos + (length + extra_length) as u64;
        if res_length > 0 {
            let next_block = hole + res_length as u64;
            let mut block = BlockInfo::default();
            if next_block < self.state.data_file_length.get()
                && s.state.dellink.get() != HA_OFFSET_ERROR
                && block.read(&self.dfile, next_block) & BLOCK_DELETED != 0
                && res_length + block.block_len < MI_DYN_MAX_BLOCK_LENGTH
            {
                self.unlink_deleted_block(s, &block)?;
                res_length += block.block_len;
            }
            let pos = &mut buff[record_end + extra_length..][..MI_DYN_DELETE_BLOCK_HEADER];
            next_delete_block = s.state.dellink.get();
            pos[0] = 0;
            mi_store(&mut pos[1..4], res_length as u64);
            mi_store(&mut pos[4..12], next_delete_block);
            pos[12..].fill(255);
            s.state.dellink.set(hole);
            self.state.del.add(1);
            self.state.empty.add(res_length as u64);
            s.state.split.add(1);
        }
        self.file_write(&buff[begin..begin + length + extra_length + del_length], filepos)?;
        buff[record_end..record_end + behind].copy_from_slice(&temp[..behind]);
        std::mem::swap(record, &mut record_end);
        *reclength -= length - head_length;
        *flag = 6;
        if del_length > 0 {
            self.update_backward_delete_link(next_delete_block, s.state.dellink.get())?;
        }
        Ok(())
    }

    /// `update_dynamic_record`
    fn update_packed(
        &mut self,
        s: &MyisamShare,
        mut filepos: u64,
        buff: &mut [u8],
        mut reclength: usize,
    ) -> HaResult<()> {
        let state = self.state.clone();
        let mut block = BlockInfo::default();
        if s.base.max_data_file_length.wrapping_sub(state.data_file_length.get()) < reclength as u64 {
            if block.read(&self.dfile, filepos) & BLOCK_BAD != 0 {
                return Err(HaError::WRONG_IN_RECORD);
            }
            if block.rec_len < reclength && !self.has_room(s, (reclength - block.rec_len) as u64) {
                return Err(HaError::RECORD_FILE_FULL);
            }
            block.second_read = false;
        }
        let (mut record, mut flag) = (REC_BUFF_OFFSET, 0);
        while reclength > 0 {
            let mut length;
            if filepos != s.state.dellink.get() {
                block.next_filepos = HA_OFFSET_ERROR;
                if block.read(&self.dfile, filepos) & BLOCK_BAD != 0 {
                    return Err(HaError::WRONG_IN_RECORD);
                }
                length = (block.filepos - filepos) as usize + block.block_len;
                if length < reclength {
                    length = self.extend_block(s, &block, length, reclength)?;
                }
            } else {
                (filepos, length) = self.find_writepos(s, reclength)?;
            }
            let next = block.next_filepos;
            self.write_part_record(s, filepos, length, next, buff, &mut record, &mut reclength, &mut flag)?;
            filepos = next;
            if filepos == HA_OFFSET_ERROR {
                // No block of the old row is left.
                filepos = s.state.dellink.get();
            }
        }
        if block.next_filepos != HA_OFFSET_ERROR {
            self.delete_dynamic_record(s, block.next_filepos, true)?;
        }
        Ok(())
    }

    /// The middle of `update_dynamic_record`: a block that is too short grows at the end of the file, or into the hole behind it.
    fn extend_block(
        &mut self,
        s: &MyisamShare,
        block: &BlockInfo,
        mut length: usize,
        reclength: usize,
    ) -> HaResult<usize> {
        let state = self.state.clone();
        let more = (reclength - length + 3 + usize::from(reclength >= 65520)).next_multiple_of(MI_DYN_ALIGN_SIZE);
        let more = (length + more).min(MI_MAX_BLOCK_LENGTH) - length;
        let end = block.filepos + block.block_len as u64;
        let file_end = state.data_file_length.get();
        if end == file_end && file_end < s.base.max_data_file_length - more as u64 {
            if self.nextpos == file_end {
                self.nextpos += more as u64;
            }
            state.data_file_length.add(more as u64);
            return Ok(length + more);
        }
        if length >= MI_MAX_BLOCK_LENGTH - MI_MIN_BLOCK_LENGTH {
            return Ok(length);
        }
        let mut hole = BlockInfo::default();
        if hole.read(&self.dfile, end) & BLOCK_DELETED == 0 {
            return Ok(length);
        }
        self.unlink_deleted_block(s, &hole)?;
        length += hole.block_len;
        if length > MI_MAX_BLOCK_LENGTH {
            let rest = (length - MI_MAX_BLOCK_LENGTH).max(MI_MIN_BLOCK_LENGTH);
            let next_pos = hole.filepos + (hole.block_len - rest) as u64;
            let dellink = s.state.dellink.get();
            self.update_backward_delete_link(dellink, next_pos)?;
            let mut header = [255; MI_DYN_DELETE_BLOCK_HEADER];
            header[0] = 0;
            mi_store(&mut header[1..4], rest as u64);
            mi_store(&mut header[4..12], dellink);
            self.file_write(&header, next_pos)?;
            s.state.dellink.set(next_pos);
            s.state.split.add(1);
            state.del.add(1);
            state.empty.add(rest as u64);
            length -= rest;
        }
        Ok(length)
    }

    /// `_mi_read_dynamic_record`
    pub fn read_dynamic_record(&mut self, s: &MyisamShare, filepos: u64, record: &mut Record) -> HaResult<()> {
        let length = self.read_blocks(s, filepos, BlockInfo::default(), None)?;
        self.update |= HA_STATE_AKTIV;
        s.rec_unpack(record, &self.rec_buff[REC_BUFF_OFFSET..REC_BUFF_OFFSET + length])
    }

    /// Reads all blocks of a row into `rec_buff`. `first` is what the head of the first one says, if it has been read.
    fn read_blocks(
        &mut self,
        s: &MyisamShare,
        mut filepos: u64,
        mut block: BlockInfo,
        mut first: Option<u32>,
    ) -> HaResult<usize> {
        let is_scan = first.is_some();
        let (mut to, mut left, mut length) = (REC_BUFF_OFFSET, 0, 0);
        let mut is_first = true;
        loop {
            if filepos == HA_OFFSET_ERROR {
                return Err(HaError::WRONG_IN_RECORD);
            }
            let kind = match first.take() {
                Some(kind) => kind,
                None => block.read(&self.dfile, filepos),
            };
            if kind & BLOCK_BAD != 0 {
                let gone = kind & (BLOCK_SYNC_ERROR | BLOCK_DELETED) != 0 && !is_scan;
                return Err(if gone {
                    HaError::RECORD_DELETED
                } else {
                    HaError::WRONG_IN_RECORD
                });
            }
            if is_first {
                if block.rec_len > s.base.max_pack_length {
                    return Err(HaError::WRONG_IN_RECORD);
                }
                length = block.rec_len;
                left = length;
                self.alloc_rec_buff(length);
                is_first = false;
            }
            if left < block.data_len || block.data_len == 0 {
                return Err(HaError::WRONG_IN_RECORD);
            }
            // A part has come with the head.
            let offset = (block.filepos - filepos) as usize;
            let here = (MI_BLOCK_INFO_HEADER_LENGTH - offset).min(block.data_len);
            let target = &mut self.rec_buff[to..to + block.data_len];
            target[..here].copy_from_slice(&block.header[offset..offset + here]);
            if here < block.data_len {
                let rest = self
                    .dfile
                    .read_exact_at(&mut target[here..], block.filepos + here as u64);
                rest.map_err(|_| HaError::WRONG_IN_RECORD)?;
            }
            left -= block.data_len;
            to += block.data_len;
            filepos = block.next_filepos;
            if left == 0 {
                return Ok(length);
            }
        }
    }

    /// `_mi_cmp_dynamic_record`: the row is still the one that was read.
    pub fn cmp_dynamic_record(&mut self, s: &MyisamShare, record: &Record) -> HaResult<()> {
        if self.opt_flag & READ_CHECK_USED == 0 {
            return Ok(());
        }
        let length = self.pack_into_buff(s, record);
        let packed = std::mem::take(&mut self.rec_buff);
        let result = match self.read_blocks(s, self.lastpos, BlockInfo::default(), None) {
            Ok(n) => {
                let row = |buff: &[u8], n| REC_BUFF_OFFSET + n <= buff.len();
                if n == length
                    && row(&packed, n)
                    && packed[REC_BUFF_OFFSET..][..n] == self.rec_buff[REC_BUFF_OFFSET..][..n]
                {
                    Ok(())
                } else {
                    Err(HaError::RECORD_CHANGED)
                }
            }
            Err(HaError::RECORD_DELETED) => Err(HaError::RECORD_CHANGED),
            Err(e) => Err(e),
        };
        self.rec_buff = packed;
        result
    }

    /// `_mi_read_rnd_dynamic_record`: the row at `filepos`, or with `skip_deleted_blocks` the next one from there.
    pub fn read_rnd_dynamic_record(
        &mut self,
        s: &MyisamShare,
        record: &mut Record,
        mut filepos: u64,
        skip_deleted_blocks: bool,
    ) -> HaResult<()> {
        let mut block = BlockInfo::default();
        loop {
            if filepos >= self.state.data_file_length.get() {
                return Err(HaError::END_OF_FILE);
            }
            let kind = block.read(&self.dfile, filepos);
            let gone = kind & (BLOCK_DELETED | BLOCK_SYNC_ERROR) != 0;
            if gone && skip_deleted_blocks {
                filepos = block.filepos + block.block_len as u64;
                block.second_read = false;
                continue;
            }
            if gone {
                self.lastpos = block.filepos;
                self.nextpos = block.filepos + block.block_len as u64;
                return Err(HaError::RECORD_DELETED);
            }
            self.lastpos = filepos;
            let nextpos = block.filepos + block.block_len as u64;
            let length = self.read_blocks(s, filepos, block, Some(kind))?;
            self.nextpos = nextpos;
            self.update |= HA_STATE_AKTIV | HA_STATE_KEY_CHANGED;
            return s.rec_unpack(record, &self.rec_buff[REC_BUFF_OFFSET..REC_BUFF_OFFSET + length]);
        }
    }
}

/// How a CHAR is shorter without its spaces: where the text begins and ends, if that is worth it.
fn without_spaces(rec: &MiColumndef, value: &[u8]) -> Option<(usize, usize)> {
    let (mut from, mut end) = (0, value.len());
    if rec.field_type == EnFieldtype::SkipEndspace {
        end = value.iter().rposition(|&c| c != b' ').map_or(0, |i| i + 1);
    } else {
        from = value.iter().position(|&c| c != b' ').unwrap_or(end);
    }
    let length = end - from;
    (length + 1 + usize::from(rec.length > 255 && length > 127) < rec.length).then_some((from, end))
}

/// The bits that say which columns are left out or shortened.
struct Flags {
    pos: usize,
    flag: u8,
    bit: u32,
}

impl Flags {
    fn push(&mut self, to: &mut [u8], on: bool) {
        self.flag |= if on { self.bit as u8 } else { 0 };
        self.bit <<= 1;
        if self.bit >= 256 {
            to[self.pos] = self.flag;
            *self = Flags {
                pos: self.pos + 1,
                flag: 0,
                bit: 1,
            };
        }
    }
}

impl MyisamShare {
    /// `_mi_rec_pack`
    pub fn rec_pack(&self, to: &mut [u8], record: &Record, checksum: u32) -> usize {
        use EnFieldtype::*;
        let mut flags = Flags {
            pos: 0,
            flag: 0,
            bit: 1,
        };
        let mut end = self.base.pack_bits;
        let mut from = 0;
        for rec in &self.rec {
            let value = &record.buf[from..from + rec.length];
            from += rec.length;
            let mut put = |to: &mut [u8], bytes: &[u8]| {
                to[end..end + bytes.len()].copy_from_slice(bytes);
                end += bytes.len();
            };
            match rec.field_type {
                Blob => {
                    let size = &value[..rec.length - BLOB_REF_LENGTH];
                    let length = blob_length(size);
                    if length > 0 {
                        put(to, size);
                        put(to, &record.blobs[rec.blob][..length]);
                    }
                    flags.push(to, length == 0);
                }
                SkipZero => {
                    let is_zero = value.iter().all(|&b| b == 0);
                    if !is_zero {
                        put(to, value);
                    }
                    flags.push(to, is_zero);
                }
                SkipEndspace | SkipPrespace => {
                    let text = without_spaces(rec, value);
                    if let Some((from, end)) = text {
                        let length = end - from;
                        if rec.length > 255 && length > 127 {
                            put(to, &[(length & 127) as u8 + 128, (length >> 7) as u8]);
                        } else {
                            put(to, &[length as u8]);
                        }
                        put(to, &value[from..end]);
                    } else {
                        put(to, value);
                    }
                    flags.push(to, text.is_some());
                }
                Varchar => {
                    let pack_length = varchar_pack_length(rec.length - 1);
                    let length = blob_length(&value[..pack_length]);
                    if pack_length == 1 {
                        put(to, &value[..1]);
                    } else {
                        store_key_length(to, &mut end, length);
                    }
                    let text = &value[pack_length..pack_length + length];
                    to[end..end + length].copy_from_slice(text);
                    end += length;
                }
                _ => put(to, value),
            }
        }
        if flags.bit != 1 {
            to[flags.pos] = flags.flag;
        }
        if self.has_checksum {
            to[end] = checksum as u8;
            end += 1;
        }
        end
    }

    /// `_mi_rec_check`: the packed row is the one that this record gives.
    pub fn rec_check(&self, record: &Record, packed: &[u8], checksum: u32, with_checksum: bool) -> bool {
        let blobs: usize = self
            .rec
            .iter()
            .filter(|r| r.field_type == EnFieldtype::Blob)
            .map(|r| record.blobs[r.blob].len())
            .sum();
        let mut buff = vec![0; self.base.pack_reclength + blobs + 1];
        let length = self.rec_pack(&mut buff, record, checksum);
        let compared = length - usize::from(self.has_checksum && !with_checksum);
        length == packed.len() && buff[..compared] == packed[..compared]
    }

    /// `_mi_rec_unpack`
    #[inline]
    pub fn rec_unpack(&self, record: &mut Record, from: &[u8]) -> HaResult<()> {
        self.try_rec_unpack(record, from).ok_or(HaError::WRONG_IN_RECORD)
    }

    fn try_rec_unpack(&self, record: &mut Record, packed: &[u8]) -> Option<()> {
        use EnFieldtype::*;
        if packed.len() < self.base.min_pack_length || packed.is_empty() {
            return None;
        }
        let (flags, mut from) = packed.split_at_checked(self.base.pack_bits)?;
        let mut min_pack_length = self.base.min_pack_length - self.base.pack_bits;
        let mut bit = 0;
        let mut to = 0;
        for rec in &self.rec {
            let value = &mut record.buf[to..to + rec.length];
            to += rec.length;
            match rec.field_type {
                Normal | Check => {
                    if min_pack_length > from.len() {
                        return None;
                    }
                    min_pack_length -= rec.length;
                    let (now, rest) = from.split_at_checked(rec.length)?;
                    value.copy_from_slice(now);
                    from = rest;
                    continue;
                }
                Varchar => {
                    let pack_length = varchar_pack_length(rec.length - 1);
                    let first = *from.first()?;
                    let length;
                    if pack_length == 1 {
                        length = first.into();
                        from = &from[1..];
                    } else {
                        let mut pos = 0;
                        if first == 255 && from.len() < 3 {
                            return None;
                        }
                        length = get_key_length(from, &mut pos);
                        from = &from[pos..];
                    }
                    if length > rec.length - pack_length {
                        return None;
                    }
                    value[..pack_length].copy_from_slice(&length.to_le_bytes()[..pack_length]);
                    let (now, rest) = from.split_at_checked(length)?;
                    value[pack_length..pack_length + length].copy_from_slice(now);
                    from = rest;
                    min_pack_length -= 1;
                    continue;
                }
                _ => {}
            }
            let is_short = flags.get(bit / 8)? & 1 << (bit % 8) != 0;
            bit += 1;
            match rec.field_type {
                Blob => {
                    let size_length = rec.length - BLOB_REF_LENGTH;
                    let blob = &mut record.blobs[rec.blob];
                    blob.clear();
                    value.fill(0);
                    if !is_short {
                        let (size, rest) = from.split_at_checked(size_length)?;
                        let (now, rest) = rest.split_at_checked(blob_length(size))?;
                        if rest.len() < min_pack_length {
                            return None;
                        }
                        value[..size_length].copy_from_slice(size);
                        blob.extend_from_slice(now);
                        from = rest;
                    }
                }
                SkipZero if is_short => value.fill(0),
                SkipEndspace | SkipPrespace if is_short => {
                    let (&first, rest) = from.split_first()?;
                    let mut length = usize::from(first);
                    from = rest;
                    if rec.length > 255 && first & 128 != 0 {
                        let (&high, rest) = from.split_first()?;
                        length = usize::from(first & 127) + (usize::from(high) << 7);
                        from = rest;
                    }
                    min_pack_length -= 1;
                    if length >= rec.length || min_pack_length + length > from.len() {
                        return None;
                    }
                    let (text, rest) = from.split_at(length);
                    from = rest;
                    value.fill(b' ');
                    if rec.field_type == SkipEndspace {
                        value[..length].copy_from_slice(text);
                    } else {
                        value[rec.length - length..].copy_from_slice(text);
                    }
                }
                _ => {
                    if matches!(rec.field_type, SkipEndspace | SkipPrespace) {
                        min_pack_length -= 1;
                    }
                    if min_pack_length + rec.length > from.len() {
                        return None;
                    }
                    let (now, rest) = from.split_at(rec.length);
                    value.copy_from_slice(now);
                    from = rest;
                }
            }
        }
        if self.has_checksum {
            from = &from[1.min(from.len())..];
        }
        let spare = bit % 8 != 0 && flags.get(bit / 8).is_some_and(|f| f >> (bit % 8) != 0);
        (from.is_empty() && !spare).then_some(())
    }
}
