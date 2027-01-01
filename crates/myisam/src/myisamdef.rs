// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/myisam/myisamdef.h, include/myisam.h, include/my_compare.h, include/my_base.h.

use crate::mf_keycache::{KeyCache, KeyFile};
use errors::HaError;
use handler::*;
use parking_lot::{Mutex, RwLock};
use std::fs::File;
use std::sync::Arc;
use std::sync::atomic::{AtomicU16, AtomicU32, AtomicU64, Ordering::Relaxed};
use strings::CharsetInfo;

pub const HA_OFFSET_ERROR: u64 = u64::MAX;

pub const MI_MAX_KEY: usize = 64;
pub const MI_MAX_KEY_LENGTH: usize = 1000;
pub const MI_MAX_KEY_SEG: usize = 16;
pub const MI_MAX_KEY_BUFF: usize = MI_MAX_KEY_LENGTH + MI_MAX_KEY_SEG * 6 + 8 + 8;
pub const MI_NAME_IEXT: &str = ".MYI";
pub const MI_NAME_DEXT: &str = ".MYD";
pub const MI_MIN_KEY_BLOCK_LENGTH: usize = 1024;
pub const MI_MAX_KEY_BLOCK_LENGTH: usize = 16384;
pub const MI_INDEX_BLOCK_MARGIN: u64 = 16;
pub const MI_MAX_KEYPTR_SIZE: usize = 5;
pub const MI_MIN_KEYBLOCK_LENGTH: usize = 50;
pub const IO_SIZE: usize = 4096;
/// `USE_WHOLE_KEY`
pub const USE_WHOLE_KEY: usize = MI_MAX_KEY_BUFF * 2;
/// `MI_UNIQUE_HASH_LENGTH`, `HA_FT_WLEN`: the weight, or the number of rows, behind a word.
pub const HA_FT_WLEN: usize = 4;
pub const HA_FT_MAXBYTELEN: usize = 336;
pub const FT_MAX_WORD_LEN_FOR_SORT: usize = 31;
pub const FT_SEGS: usize = 2;
/// `SPDIMS`: a rectangle has two dimensions.
pub const SPDIMS: usize = 2;

// `ha_base_keytype` beside `KeyType`.
pub const END: u8 = 0;
pub const TEXT: u8 = KeyType::Text as u8;
pub const BINARY: u8 = KeyType::Binary as u8;
pub const SHORT_INT: u8 = KeyType::ShortInt as u8;
pub const LONG_INT: u8 = KeyType::LongInt as u8;
pub const FLOAT: u8 = KeyType::Float as u8;
pub const DOUBLE: u8 = KeyType::Double as u8;
pub const NUM: u8 = KeyType::Num as u8;
pub const USHORT_INT: u8 = KeyType::UshortInt as u8;
pub const ULONG_INT: u8 = KeyType::UlongInt as u8;
pub const LONGLONG: u8 = KeyType::Longlong as u8;
pub const ULONGLONG: u8 = KeyType::Ulonglong as u8;
pub const INT24: u8 = KeyType::Int24 as u8;
pub const UINT24: u8 = KeyType::Uint24 as u8;
pub const INT8: u8 = KeyType::Int8 as u8;
pub const VARTEXT1: u8 = KeyType::Vartext1 as u8;
pub const VARBINARY1: u8 = KeyType::Varbinary1 as u8;
pub const VARTEXT2: u8 = KeyType::Vartext2 as u8;
pub const VARBINARY2: u8 = KeyType::Varbinary2 as u8;
pub const BIT: u8 = KeyType::Bit as u8;

// Flags of `HaKeyseg`, beside those that `KeyPart` has too.
pub const HA_SPACE_PACK: u16 = 1;
pub const HA_NULL_PART: u16 = 16;
pub const HA_SWAP_KEY: u16 = 64;
/// `HA_PACK_KEY` of the first part.
pub const SEG_PACK_KEY: u16 = 2;
pub const HA_NO_SORT: u16 = 256;

// `ha_open_options`, `HA_CREATE_…`
pub const HA_OPEN_ABORT_IF_CRASHED: u32 = 16;
pub const HA_PACK_RECORD: u32 = 2;
pub const HA_CREATE_TMP_TABLE: u32 = 4;
pub const HA_CREATE_CHECKSUM: u32 = 8;
pub const HA_CREATE_DELAY_KEY_WRITE: u32 = 64;
pub const HA_CREATE_RELIES_ON_SQL_LAYER: u32 = 128;
pub const HA_OPTION_TMP_TABLE: u64 = 16;
pub const HA_OPTION_RELIES_ON_SQL_LAYER: u64 = 512;
pub const HA_OPTION_TEMP_COMPRESS_RECORD: u64 = 16384;
/// The rows are not all of one length, so that a pointer to one counts bytes.
pub const PACKED_OR_COMPRESSED: u64 = HA_OPTION_PACK_RECORD | HA_OPTION_COMPRESS_RECORD;

// `nextflag`: how a search goes on.
pub const SEARCH_FIND: u32 = 1;
pub const SEARCH_NO_FIND: u32 = 2;
pub const SEARCH_SAME: u32 = 4;
pub const SEARCH_BIGGER: u32 = 8;
pub const SEARCH_SMALLER: u32 = 16;
pub const SEARCH_UPDATE: u32 = 64;
pub const SEARCH_PREFIX: u32 = 128;
pub const SEARCH_LAST: u32 = 256;
pub const SEARCH_NULL_ARE_EQUAL: u32 = 32768;
pub const SEARCH_NULL_ARE_NOT_EQUAL: u32 = 65536;

// `MI_INFO::opt_flag`
pub const READ_CHECK_USED: u32 = 4;
pub const KEY_READ_USED: u32 = 8;
pub const REMEMBER_OLD_POS: u32 = 64;
/// `OPT_NO_ROWS`
pub const OPT_NO_ROWS: u32 = 32;

// `MI_INFO::update`
pub const HA_STATE_CHANGED: u32 = 1;
pub const HA_STATE_AKTIV: u32 = 2;
pub const HA_STATE_WRITTEN: u32 = 4;
pub const HA_STATE_DELETED: u32 = 8;
pub const HA_STATE_NEXT_FOUND: u32 = 16;
pub const HA_STATE_PREV_FOUND: u32 = 32;
pub const HA_STATE_KEY_CHANGED: u32 = 128;
pub const HA_STATE_ROW_CHANGED: u32 = 1024;

// `MI_STATE_INFO::changed`
pub const STATE_CHANGED: u8 = 1;
pub const STATE_CRASHED: u8 = 2;
pub const STATE_CRASHED_ON_REPAIR: u8 = 4;
pub const STATE_NOT_ANALYZED: u8 = 8;
pub const STATE_NOT_OPTIMIZED_KEYS: u8 = 16;
pub const STATE_NOT_SORTED_PAGES: u8 = 32;

/// `mi_uint2korr` to `mi_uint8korr`: a number as long as the slice, the highest byte first.
#[inline]
pub fn mi_korr(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0, |n, &b| n << 8 | u64::from(b))
}

/// `mi_int2store` to `mi_int8store`
#[inline]
pub fn mi_store(to: &mut [u8], n: u64) {
    let from = 8 - to.len();
    to.copy_from_slice(&n.to_be_bytes()[from..]);
}

/// `mi_getint`: how many bytes of a key page are used.
#[inline]
pub fn mi_getint(page: &[u8]) -> usize {
    (usize::from(page[0]) << 8 | usize::from(page[1])) & 32767
}

#[inline]
pub fn mi_putint(page: &mut [u8], used: usize, nod: usize) {
    mi_store(&mut page[..2], (used + if nod > 0 { 32768 } else { 0 }) as u64);
}

/// `get_key_length`: the length at `*pos`, which goes behind it.
#[inline]
pub fn get_key_length(key: &[u8], pos: &mut usize) -> usize {
    let first = key[*pos];
    if first != 255 {
        *pos += 1;
        return first.into();
    }
    *pos += 3;
    mi_korr(&key[*pos - 2..*pos]) as usize
}

/// `get_pack_length`: how many bytes a length takes.
#[inline]
pub fn get_pack_length(length: usize) -> usize {
    if length >= 255 { 3 } else { 1 }
}

/// `store_key_length_inc`
#[inline]
pub fn store_key_length(key: &mut [u8], pos: &mut usize, length: usize) {
    if length < 255 {
        key[*pos] = length as u8;
        *pos += 1;
    } else {
        key[*pos] = 255;
        mi_store(&mut key[*pos + 1..*pos + 3], length as u64);
        *pos += 3;
    }
}

/// `mi_get_pointer_length`: bytes of a pointer into a file of this length, `def` if it is 0.
pub fn mi_get_pointer_length(file_length: u64, def: usize) -> usize {
    match file_length {
        0 => def,
        n if n >= 1 << 48 => 7,
        n if n >= 1 << 40 => 6,
        n if n >= 1 << 32 => 5,
        n if n >= 1 << 24 => 4,
        n if n >= 1 << 16 => 3,
        _ => 2,
    }
}

/// The error of a system call.
pub fn io_error(e: std::io::Error) -> HaError {
    // Too few bytes: `my_errno` is `HA_ERR_FILE_TOO_SHORT`.
    e.raw_os_error().map_or(HaError::FILE_TOO_SHORT, HaError)
}

/// A number that every opening of a table reads and only the one that has it locked changes.
#[derive(Debug, Default)]
pub struct Shared64(AtomicU64);

impl Shared64 {
    pub const fn new(n: u64) -> Shared64 {
        Shared64(AtomicU64::new(n))
    }
    #[inline]
    pub fn get(&self) -> u64 {
        self.0.load(Relaxed)
    }
    #[inline]
    pub fn set(&self, n: u64) {
        self.0.store(n, Relaxed);
    }
    #[inline]
    pub fn add(&self, n: u64) {
        self.set(self.get().wrapping_add(n));
    }
    #[inline]
    pub fn sub(&self, n: u64) {
        self.set(self.get().wrapping_sub(n));
    }
}

#[derive(Debug, Default)]
pub struct Shared32(AtomicU32);

impl Shared32 {
    pub const fn new(n: u32) -> Shared32 {
        Shared32(AtomicU32::new(n))
    }
    /// Counts on, and gives the new number.
    pub fn next(&self) -> u32 {
        self.0.fetch_add(1, Relaxed) + 1
    }
    #[inline]
    pub fn get(&self) -> u32 {
        self.0.load(Relaxed)
    }
    #[inline]
    pub fn set(&self, n: u32) {
        self.0.store(n, Relaxed);
    }
    #[inline]
    pub fn add(&self, n: u32) {
        self.0.fetch_add(n, Relaxed);
    }
    #[inline]
    pub fn has(&self, bits: u32) -> bool {
        self.get() & bits != 0
    }
    pub fn insert(&self, bits: u32) {
        self.0.fetch_or(bits, Relaxed);
    }
    pub fn remove(&self, bits: u32) {
        self.0.fetch_and(!bits, Relaxed);
    }
}

/// `MI_STATUS_INFO`: how much there is. Who adds rows while others read has a copy of its own (`mi_get_status`).
#[derive(Debug, Default)]
pub struct MiStatusInfo {
    pub records: Shared64,
    pub del: Shared64,
    /// Bytes of deleted rows.
    pub empty: Shared64,
    pub key_empty: Shared64,
    pub key_file_length: Shared64,
    pub data_file_length: Shared64,
    pub checksum: Shared32,
}

impl MiStatusInfo {
    pub fn copy_from(&self, other: &MiStatusInfo) {
        self.records.set(other.records.get());
        self.del.set(other.del.get());
        self.empty.set(other.empty.get());
        self.key_empty.set(other.key_empty.get());
        self.key_file_length.set(other.key_file_length.get());
        self.data_file_length.set(other.data_file_length.get());
        self.checksum.set(other.checksum.get());
    }
}

/// `MI_STATE_INFO::header`
#[derive(Clone, Debug, Default)]
pub struct Header {
    pub file_version: [u8; 4],
    pub options: u16,
    pub header_length: u16,
    pub state_info_length: u16,
    pub base_info_length: u16,
    pub base_pos: u16,
    pub key_parts: u16,
    pub unique_key_parts: u16,
    pub keys: u8,
    pub uniques: u8,
    pub language: u8,
    pub max_block_size_index: u8,
    pub fulltext_keys: u8,
}

/// `MYISAM_SHARE::r_locks`, `w_locks`, `tot_locks`, which change under `intern_lock`.
#[derive(Debug, Default)]
pub struct LockCounts {
    pub r_locks: Shared32,
    pub w_locks: Shared32,
    pub tot_locks: Shared32,
}

/// `MI_STATE_INFO`: the first part of the .MYI, which changes with the table.
#[derive(Debug, Default)]
pub struct MiStateInfo {
    pub header: Header,
    pub state: Arc<MiStatusInfo>,
    /// Rows and holes in the data file.
    pub split: Shared64,
    /// The first hole.
    pub dellink: Shared64,
    pub auto_increment: Shared64,
    pub process: Shared32,
    pub unique: Shared32,
    pub update_count: Shared32,
    pub status: Shared32,
    pub rec_per_key_part: Vec<Shared32>,
    pub key_root: Vec<Shared64>,
    /// The first free page of each size.
    pub key_del: Vec<Shared64>,
    pub rec_per_key_rows: Shared64,
    pub sec_index_changed: Shared32,
    pub sec_index_used: Shared32,
    pub key_map: Shared64,
    pub version: Shared32,
    pub create_time: Shared64,
    pub recover_time: Shared64,
    pub check_time: Shared64,
    pub sortkey: Shared32,
    pub open_count: Shared32,
    /// `STATE_…`
    pub changed: Shared32,
    pub locks: LockCounts,
}

/// `MI_BASE_INFO`: what CREATE TABLE has settled.
#[derive(Clone, Debug, Default)]
pub struct MiBaseInfo {
    pub keystart: u64,
    pub max_data_file_length: u64,
    pub max_key_file_length: u64,
    pub margin_key_file_length: u64,
    pub records: u64,
    pub reloc: u64,
    pub mean_row_length: u32,
    pub reclength: usize,
    pub pack_reclength: usize,
    pub min_pack_length: usize,
    pub max_pack_length: usize,
    pub min_block_length: usize,
    pub fields: usize,
    pub pack_fields: usize,
    pub rec_reflength: usize,
    pub key_reflength: usize,
    pub keys: usize,
    /// The key of the AUTO_INCREMENT column, counted from 1.
    pub auto_key: usize,
    pub blobs: usize,
    pub pack_bits: usize,
    pub max_key_block_length: usize,
    pub max_key_length: usize,
    pub extra_alloc_bytes: u16,
    pub extra_alloc_procent: u8,
}

/// `HA_KEYSEG`: a part of a key.
#[derive(Clone, Copy, Debug, Default)]
pub struct HaKeyseg {
    pub charset: Option<&'static CharsetInfo>,
    pub start: usize,
    pub null_pos: usize,
    pub bit_pos: usize,
    pub flag: u16,
    pub length: usize,
    pub language: u16,
    /// `KeyType`, or `END` behind the last part; its length is that of the pointer to the row.
    pub key_type: u8,
    pub null_bit: u8,
    /// Of BIT the first bit; else how many bytes the length of the value has.
    pub bit_start: u8,
    pub bit_length: u8,
    /// Which of `Record::blobs` it is.
    pub blob: usize,
}

impl HaKeyseg {
    pub fn is(&self, key_type: KeyType) -> bool {
        self.key_type == key_type as u8
    }
    /// A length stands before the value.
    #[inline]
    pub fn has_length(&self) -> bool {
        self.flag & (HA_VAR_LENGTH_PART | HA_BLOB_PART | HA_SPACE_PACK) != 0
    }
    pub fn is_text(&self) -> bool {
        self.is(KeyType::Text) || self.is(KeyType::Vartext1) || self.is(KeyType::Vartext2)
    }
}

/// `MI_KEYDEF::bin_search`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SearchKind {
    #[default]
    Bin,
    Seq,
    Prefix,
}

/// `MI_KEYDEF::pack_key`, `store_key`, `get_key`: how keys lie in a page.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PackKind {
    /// All of one length.
    #[default]
    Static,
    /// Of different length, each whole.
    Var,
    /// The start of the first part that it has in common with the key before is left out.
    VarPack,
    /// The same, of all bytes of the key.
    BinPack,
}

/// `MI_KEYDEF`
#[derive(Debug, Default)]
pub struct MiKeydef {
    pub keysegs: usize,
    pub(crate) flag: AtomicU16,
    pub key_alg: u8,
    pub block_length: usize,
    pub underflow_block_length: usize,
    pub keylength: usize,
    pub minlength: usize,
    pub maxlength: usize,
    pub block_size_index: usize,
    /// It grows when the tree changes, under its lock.
    pub version: Shared32,
    /// The parts, and one of type `END` behind them.
    pub seg: Vec<HaKeyseg>,
    /// The columns of a full-text or spatial key, whose parts are others.
    pub columns: Vec<HaKeyseg>,
    pub ftkey_nr: usize,
    pub search: SearchKind,
    pub pack: PackKind,
}

pub const HA_KEY_ALG_BTREE: u8 = 1;
pub const HA_KEY_ALG_RTREE: u8 = 2;

impl MiKeydef {
    #[inline]
    pub fn flag(&self) -> u32 {
        self.flag.load(Relaxed).into()
    }
    pub fn has(&self, flags: u32) -> bool {
        self.flag() & flags != 0
    }
    pub fn set_flag(&self, flag: u32) {
        self.flag.store(flag as u16, Relaxed);
    }
    pub fn segs(&self) -> &[HaKeyseg] {
        &self.seg[..self.seg.len() - 1]
    }
    /// Its keys are no longer all of one length in a page.
    #[inline]
    pub fn is_var_length(&self) -> bool {
        self.pack != PackKind::Static
    }
}

/// `MI_COLUMNDEF::type`: `en_fieldtype`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u16)]
pub enum EnFieldtype {
    #[default]
    Normal,
    SkipEndspace,
    SkipPrespace,
    SkipZero,
    Blob,
    Constant,
    Intervall,
    Zero,
    Varchar,
    Check,
}

impl EnFieldtype {
    pub fn from_number(n: u64) -> Option<EnFieldtype> {
        use EnFieldtype::*;
        let all = [
            Normal,
            SkipEndspace,
            SkipPrespace,
            SkipZero,
            Blob,
            Constant,
            Intervall,
            Zero,
            Varchar,
            Check,
        ];
        all.get(n as usize).copied()
    }
}

/// `MI_COLUMNDEF`: a column, or bytes between columns.
#[derive(Clone, Debug, Default)]
pub struct MiColumndef {
    pub field_type: EnFieldtype,
    pub length: usize,
    pub null_bit: u8,
    pub null_pos: u16,
    /// Of a blob which of `Record::blobs` it is.
    pub blob: usize,
}

/// `MYISAM_SHARE`: a table, for all who have it open.
#[derive(Debug)]
pub struct MyisamShare {
    pub state: Arc<MiStateInfo>,
    pub base: MiBaseInfo,
    /// The tree of the rows of one word in a full-text key.
    pub ft2_keyinfo: MiKeydef,
    pub keyinfo: Vec<MiKeydef>,
    pub rec: Vec<MiColumndef>,
    pub unique_file_name: String,
    pub data_file_name: String,
    pub index_file_name: String,
    pub key_cache: RwLock<Arc<KeyCache>>,
    pub kfile: RwLock<Arc<KeyFile>>,
    /// The process that this server is.
    pub this_process: u32,
    pub last_process: Shared32,
    /// Read only: the medium does not allow more, or the table is packed.
    pub read_only: bool,
    pub options: u64,
    /// 0: another opening of the table shall read the file again.
    pub last_version: Shared32,
    pub is_log_table: Shared32,
    pub changed: Shared32,
    pub global_changed: Shared32,
    pub not_flushed: Shared32,
    pub temporary: Shared32,
    pub delay_key_write: Shared32,
    /// Rows may be added at the end while others read.
    pub concurrent_insert: bool,
    pub has_checksum: bool,
    pub lock: Arc<ThrLock>,
    pub intern_lock: Mutex<InternLock>,
    pub key_root_lock: Vec<RwLock<()>>,
}

/// How often a table is open, and by whom it is used.
#[derive(Debug, Default)]
pub struct InternLock {
    pub reopen: u32,
    /// `in_use`: the sessions that have it locked.
    pub in_use: Vec<u32>,
}

impl MyisamShare {
    #[inline]
    pub fn is_packed(&self) -> bool {
        self.options & PACKED_OR_COMPRESSED != 0
    }
    /// `mi_test_if_nod`: bytes of a pointer to a page before each key, 0 in a leaf.
    #[inline]
    pub fn test_if_nod(&self, page: &[u8]) -> usize {
        if page[0] & 128 != 0 { self.base.key_reflength } else { 0 }
    }
    pub fn is_key_active(&self, key: usize) -> bool {
        self.state.key_map.get() & 1 << key != 0
    }
    /// `mi_mark_crashed`
    pub fn mark_crashed(&self) {
        self.state.changed.insert(STATE_CRASHED.into());
    }
    pub fn is_crashed(&self) -> bool {
        self.state.changed.has(STATE_CRASHED.into())
    }
}

/// `mi_get_mask_all_keys_active`
pub fn mi_get_mask_all_keys_active(keys: usize) -> u64 {
    if keys < 64 { (1 << keys) - 1 } else { !0 }
}

/// `F_UNLCK`, `F_RDLCK`, `F_WRLCK`, `F_EXTRA_LCK`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LockType {
    #[default]
    Unlock,
    Read,
    Write,
    /// The table is this session's alone: nothing is written when a statement ends.
    Extra,
}

/// Where the keys of rows go that are written together (`MI_INFO::bulk_insert`), by the number of the key.
pub type BulkInsert = Vec<Option<crate::mi_write::BulkTree>>;

/// `uchar keybuff[MI_MAX_KEY_BUFF]`
pub type KeyBuff = [u8; MI_MAX_KEY_BUFF];

/// `MI_INFO`: one opening of a table.
#[derive(Debug)]
pub struct MiInfo {
    pub s: Arc<MyisamShare>,
    /// That of the table, or a copy from when it was locked.
    pub state: Arc<MiStatusInfo>,
    pub append_insert_at_end: bool,
    pub bulk_insert: Option<BulkInsert>,
    /// The pages of the tree of a word that has just got one of its own.
    pub ft1_to_ft2: Option<Vec<u8>>,
    pub dfile: Arc<File>,
    /// Two key pages, `lastkey` and the key that is searched for.
    pub buff: Vec<u8>,
    pub lastkey: Vec<u8>,
    pub lastkey2: Vec<u8>,
    pub save_lastkey: Vec<u8>,
    /// Takes the place of `lastkey` while that is searched for.
    pub search_key: Vec<u8>,
    pub rnext_same_key: Vec<u8>,
    /// The packed row, behind `REC_BUFF_OFFSET` bytes.
    pub rec_buff: Vec<u8>,
    /// Pages of the tree while a change goes down, kept for their memory.
    pub page_buffs: Vec<Vec<u8>>,
    /// The place in the page `buff` where the last search ended, and the end of the page.
    pub int_keypos: usize,
    pub int_maxpos: usize,
    pub int_nod_flag: usize,
    pub int_keytree_version: u32,
    pub read_key_only: bool,
    pub this_unique: u32,
    pub last_unique: u32,
    pub this_loop: u32,
    pub last_loop: u32,
    pub lastpos: u64,
    pub nextpos: u64,
    pub save_lastpos: u64,
    pub last_keypage: u64,
    pub last_search_keypage: u64,
    pub dupp_key_pos: u64,
    pub checksum: u32,
    /// `READ_CHECK_USED` and the like.
    pub opt_flag: u32,
    /// `HA_STATE_…`
    pub update: u32,
    /// -1: none.
    pub lastinx: i32,
    pub save_lastinx: i32,
    pub save_update: u32,
    pub lastkey_length: usize,
    pub last_rkey_length: usize,
    pub last_key_func: RkeyFunction,
    pub errkey: i32,
    pub lock_type: LockType,
    pub quick_mode: bool,
    pub page_changed: bool,
    /// `buff` has another page than `last_search_keypage`.
    pub buff_used: bool,
    pub set_rnext_same_key: bool,
    /// The session, for the list of who uses the table.
    pub thread_id: u32,
    /// `mi_print_error`: errors that are to be reported beside the one that the caller gets.
    pub reports: Vec<HaError>,
    pub lock: ThrLockData,
}

impl MiInfo {
    /// `mi_print_error`
    #[cold]
    pub fn print_error(&mut self, error: HaError) -> HaError {
        self.reports.push(error);
        error
    }

    /// `mi_print_error(HA_ERR_CRASHED)`, `set_my_errno(HA_ERR_CRASHED)`
    #[cold]
    pub fn crashed(&mut self) -> HaError {
        self.print_error(HaError::CRASHED)
    }

    /// The lock that it has on the table may have changed what it sees of it.
    #[inline]
    pub fn sync_status(&mut self) {
        if self.lock.status_changed {
            self.take_status();
        }
    }

    fn take_status(&mut self) {
        self.lock.status_changed = false;
        let status = self.lock.status.clone().and_then(|status| status.downcast().ok());
        self.state = status.unwrap_or_else(|| self.s.state.state.clone());
        self.append_insert_at_end = self.lock.concurrent_insert;
    }

    /// A page of the tree and room for a key that makes it too long.
    pub fn take_page_buff(&mut self, keyinfo: &MiKeydef) -> Vec<u8> {
        let length = keyinfo.block_length + MI_MAX_KEY_BUFF * 2;
        let mut buff = self.page_buffs.pop().unwrap_or_default();
        if buff.len() < length {
            buff.resize(length, 0);
        }
        buff
    }
}
