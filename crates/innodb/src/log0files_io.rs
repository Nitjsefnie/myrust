// Copyright (c) 1995, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/log/log0files_io.cc, storage/innobase/include/log0files_io.h,
// storage/innobase/include/log0constants.h, storage/innobase/include/log0types.h.
//! The redo log's format on the disk. `#innodb_redo` has files `#ib_redoN` of consecutive numbers, whose log positions
//! (LSN) follow each other. A file begins with a header, two checkpoint blocks and the key for encryption; then come
//! blocks of 512 bytes, each with a header and a checksum. A log position counts these too.

use std::path::{Path, PathBuf};

use crate::mach0data::*;
use crate::univ::*;
use crate::ut0crc32::*;

pub const OS_FILE_LOG_BLOCK_SIZE: usize = 512;
const BLOCK: u64 = OS_FILE_LOG_BLOCK_SIZE as u64;
pub const LOG_DIRECTORY_NAME: &str = "#innodb_redo";
const LOG_FILE_BASE_NAME: &str = "#ib_redo";
pub const LOG_N_FILES: u64 = 32;
pub const LOG_FILE_MIN_SIZE: u64 = 64 * 1024;
pub const LOG_CAPACITY_MIN: u64 = 8 * 1024 * 1024;
pub const LOG_CAPACITY_MAX: u64 = 512 * 1024 * 1024 * 1024;
/// The first log position of a new instance
pub const LOG_START_LSN: lsn_t = 16 * BLOCK;

pub const LOG_CHECKPOINT_1: u64 = BLOCK;
pub const LOG_ENCRYPTION: u64 = 2 * BLOCK;
pub const LOG_CHECKPOINT_2: u64 = 3 * BLOCK;
pub const LOG_FILE_HDR_SIZE: u64 = 4 * BLOCK;

const LOG_HEADER_FORMAT: usize = 0;
const LOG_HEADER_LOG_UUID: usize = 4;
const LOG_HEADER_START_LSN: usize = 8;
const LOG_HEADER_CREATOR: usize = 16;
const LOG_HEADER_CREATOR_MAX_LENGTH: usize = 31;
const LOG_HEADER_FLAGS: usize = LOG_HEADER_CREATOR + LOG_HEADER_CREATOR_MAX_LENGTH + 1;
const LOG_HEADER_CREATOR_CURRENT: &str = "MySQL 9.7.4";
pub const LOG_HEADER_FLAG_NO_LOGGING: u32 = 1 << 0;
pub const LOG_HEADER_FLAG_CRASH_UNSAFE: u32 = 1 << 1;
pub const LOG_HEADER_FLAG_NOT_INITIALIZED: u32 = 1 << 2;
pub const LOG_HEADER_FLAG_FILE_FULL: u32 = 1 << 3;
/// `Log_format::VERSION_8_0_30`
pub const LOG_FORMAT_CURRENT: u32 = 6;
const LOG_CHECKPOINT_LSN: usize = 8;

const LOG_BLOCK_MAX_NO: u64 = 0x4000_0000;
const LOG_BLOCK_HDR_NO: usize = 0;
const LOG_BLOCK_HDR_DATA_LEN: usize = 4;
const LOG_BLOCK_ENCRYPT_BIT_MASK: usize = 0x8000;
const LOG_BLOCK_FIRST_REC_GROUP: usize = 6;
const LOG_BLOCK_EPOCH_NO: usize = 8;
pub const LOG_BLOCK_HDR_SIZE: usize = 12;
pub const LOG_BLOCK_TRL_SIZE: usize = 4;
/// Where the data of a block ends
pub const LOG_BLOCK_DATA_END: usize = OS_FILE_LOG_BLOCK_SIZE - LOG_BLOCK_TRL_SIZE;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Log_file_header {
    pub format: u32,
    pub log_uuid: u32,
    pub start_lsn: lsn_t,
    pub creator: String,
    pub flags: u32,
}

impl Log_file_header {
    pub fn new(start_lsn: lsn_t, log_uuid: u32) -> Self {
        Log_file_header {
            format: LOG_FORMAT_CURRENT,
            log_uuid,
            start_lsn,
            creator: LOG_HEADER_CREATOR_CURRENT.into(),
            flags: 0,
        }
    }

    /// `log_file_header_serialize`
    pub fn write(&self) -> [u8; OS_FILE_LOG_BLOCK_SIZE] {
        let mut b = [0; OS_FILE_LOG_BLOCK_SIZE];
        mach_write_to_4(&mut b, LOG_HEADER_FORMAT, self.format);
        mach_write_to_4(&mut b, LOG_HEADER_LOG_UUID, self.log_uuid);
        mach_write_to_8(&mut b, LOG_HEADER_START_LSN, self.start_lsn);
        let c = self.creator.as_bytes();
        let n = c.len().min(LOG_HEADER_CREATOR_MAX_LENGTH);
        b[LOG_HEADER_CREATOR..LOG_HEADER_CREATOR + n].copy_from_slice(&c[..n]);
        mach_write_to_4(&mut b, LOG_HEADER_FLAGS, self.flags);
        log_block_store_checksum(&mut b);
        b
    }

    /// `log_file_header_deserialize`. `None` if the block is damaged.
    pub fn read(b: &[u8]) -> Option<Self> {
        let c = &b[LOG_HEADER_CREATOR..LOG_HEADER_CREATOR + LOG_HEADER_CREATOR_MAX_LENGTH];
        let c = &c[..c.iter().position(|&x| x == 0).unwrap_or(c.len())];
        log_block_checksum_is_ok(b).then(|| Log_file_header {
            format: mach_read_from_4(b, LOG_HEADER_FORMAT),
            log_uuid: mach_read_from_4(b, LOG_HEADER_LOG_UUID),
            start_lsn: mach_read_from_8(b, LOG_HEADER_START_LSN),
            creator: String::from_utf8_lossy(c).into_owned(),
            flags: mach_read_from_4(b, LOG_HEADER_FLAGS),
        })
    }
}

pub fn log_checkpoint_header_write(checkpoint_lsn: lsn_t) -> [u8; OS_FILE_LOG_BLOCK_SIZE] {
    let mut b = [0; OS_FILE_LOG_BLOCK_SIZE];
    mach_write_to_8(&mut b, LOG_CHECKPOINT_LSN, checkpoint_lsn);
    log_block_store_checksum(&mut b);
    b
}

/// `None` if the block has no checkpoint
pub fn log_checkpoint_header_read(b: &[u8]) -> Option<lsn_t> {
    let lsn = mach_read_from_8(b, LOG_CHECKPOINT_LSN);
    (log_block_checksum_is_ok(b) && lsn != 0).then_some(lsn)
}

pub fn log_block_store_checksum(b: &mut [u8]) {
    let c = ut_crc32(&b[..LOG_BLOCK_DATA_END]);
    mach_write_to_4(b, LOG_BLOCK_DATA_END, c);
}

pub fn log_block_checksum_is_ok(b: &[u8]) -> bool {
    mach_read_from_4(b, LOG_BLOCK_DATA_END) == ut_crc32(&b[..LOG_BLOCK_DATA_END])
}

pub fn log_block_convert_lsn_to_hdr_no(lsn: lsn_t) -> u32 {
    1 + (lsn / BLOCK % LOG_BLOCK_MAX_NO) as u32
}

pub fn log_block_convert_lsn_to_epoch_no(lsn: lsn_t) -> u32 {
    1 + (lsn / BLOCK / LOG_BLOCK_MAX_NO) as u32
}

/// `Log_data_block_header`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Log_data_block_header {
    pub hdr_no: u32,
    pub data_len: usize,
    pub is_encrypted: bool,
    /// Where the first mini-transaction that begins in the block does, 0 if none does
    pub first_rec_group: usize,
    pub epoch_no: u32,
}

impl Log_data_block_header {
    pub fn read(b: &[u8]) -> Self {
        let len = mach_read_from_2(b, LOG_BLOCK_HDR_DATA_LEN);
        Log_data_block_header {
            hdr_no: mach_read_from_4(b, LOG_BLOCK_HDR_NO) & 0x7FFF_FFFF,
            data_len: len & !LOG_BLOCK_ENCRYPT_BIT_MASK,
            is_encrypted: len & LOG_BLOCK_ENCRYPT_BIT_MASK != 0,
            first_rec_group: mach_read_from_2(b, LOG_BLOCK_FIRST_REC_GROUP),
            epoch_no: mach_read_from_4(b, LOG_BLOCK_EPOCH_NO),
        }
    }
}

/// The header of the block of `lsn`, without length and first group
pub fn log_block_init(lsn: lsn_t) -> [u8; LOG_BLOCK_HDR_SIZE] {
    let mut h = [0; LOG_BLOCK_HDR_SIZE];
    mach_write_to_4(&mut h, LOG_BLOCK_HDR_NO, log_block_convert_lsn_to_hdr_no(lsn));
    mach_write_to_4(&mut h, LOG_BLOCK_EPOCH_NO, log_block_convert_lsn_to_epoch_no(lsn));
    h
}

pub fn log_block_get_first_rec_group(b: &[u8]) -> usize {
    mach_read_from_2(b, LOG_BLOCK_FIRST_REC_GROUP)
}

pub fn log_block_set_first_rec_group(b: &mut [u8], o: usize) {
    mach_write_to_2(b, LOG_BLOCK_FIRST_REC_GROUP, o);
}

pub fn log_block_set_data_len(b: &mut [u8], len: usize) {
    mach_write_to_2(b, LOG_BLOCK_HDR_DATA_LEN, len);
}

/// `recv_calc_lsn_on_data_add`: the position `len` bytes of records after `lsn`
pub fn log_lsn_add(lsn: lsn_t, len: u64) -> lsn_t {
    let frag = lsn % BLOCK - LOG_BLOCK_HDR_SIZE as u64;
    let data = (LOG_BLOCK_DATA_END - LOG_BLOCK_HDR_SIZE) as u64;
    lsn + len + (len + frag) / data * (LOG_BLOCK_HDR_SIZE + LOG_BLOCK_TRL_SIZE) as u64
}

pub fn log_file_path(dir: &Path, id: u64) -> PathBuf {
    dir.join(format!("{LOG_FILE_BASE_NAME}{id}"))
}

/// A file that waits for its use
pub fn log_file_path_for_unused_file(dir: &Path, id: u64) -> PathBuf {
    dir.join(format!("{LOG_FILE_BASE_NAME}{id}_tmp"))
}

/// Number of a log file by its name, and whether it is an unused one
pub fn log_file_parse_name(name: &str) -> Option<(u64, bool)> {
    let n = name.strip_prefix(LOG_FILE_BASE_NAME)?;
    match n.strip_suffix("_tmp") {
        Some(n) => Some((n.parse().ok()?, true)),
        None => Some((n.parse().ok()?, false)),
    }
}
