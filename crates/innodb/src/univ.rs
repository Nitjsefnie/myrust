// Copyright (c) 1994, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/include/univ.i, storage/innobase/include/ut0byte.h,
// storage/innobase/include/buf0types.h.
//! Constants and number types that every module uses.

use std::sync::atomic::{AtomicU32, Ordering};

pub type page_no_t = u32;
pub type space_id_t = u32;
pub type lsn_t = u64;
pub type trx_id_t = u64;
pub type table_id_t = u64;
pub type index_id_t = u64;
pub type roll_ptr_t = u64;
pub type undo_no_t = u64;
pub type row_version_t = u16;

pub const FIL_NULL: page_no_t = 0xFFFF_FFFF;
pub const SPACE_UNKNOWN: space_id_t = 0xFFFF_FFFF;
pub const PAGE_NO_MAX: page_no_t = 0xFFFF_FFFF;
pub const TRX_SYS_SPACE: space_id_t = 0;
pub const ULINT_UNDEFINED: usize = usize::MAX;

pub const UNIV_ZIP_SIZE_SHIFT_MIN: u32 = 10;
pub const UNIV_ZIP_SIZE_SHIFT_MAX: u32 = 14;
pub const UNIV_PAGE_SIZE_SHIFT_MIN: u32 = 12;
pub const UNIV_PAGE_SIZE_SHIFT_MAX: u32 = 16;
pub const UNIV_PAGE_SIZE_SHIFT_ORIG: u32 = 14;
pub const UNIV_PAGE_SSIZE_ORIG: u32 = UNIV_PAGE_SIZE_SHIFT_ORIG - 9;
pub const UNIV_PAGE_SIZE_MIN: usize = 1 << UNIV_PAGE_SIZE_SHIFT_MIN;
pub const UNIV_PAGE_SIZE_MAX: usize = 1 << UNIV_PAGE_SIZE_SHIFT_MAX;
pub const UNIV_PAGE_SIZE_ORIG: usize = 1 << UNIV_PAGE_SIZE_SHIFT_ORIG;
pub const UNIV_ZIP_SIZE_MIN: usize = 1 << UNIV_ZIP_SIZE_SHIFT_MIN;
pub const UNIV_ZIP_SIZE_MAX: usize = 1 << UNIV_ZIP_SIZE_SHIFT_MAX;
pub const UNIV_PAGE_SSIZE_MIN: u32 = UNIV_PAGE_SIZE_SHIFT_MIN - UNIV_ZIP_SIZE_SHIFT_MIN + 1;
pub const UNIV_PAGE_SSIZE_MAX: u32 = UNIV_PAGE_SIZE_SHIFT_MAX - UNIV_ZIP_SIZE_SHIFT_MIN + 1;

/// Length of a field that is SQL NULL.
pub const UNIV_SQL_NULL: u32 = u32::MAX;
/// Length of a column added instantly after the record was written: the value is the column's default.
pub const UNIV_SQL_ADD_COL_DEFAULT: u32 = UNIV_SQL_NULL - 1;
pub const UNIV_NO_INDEX_VALUE: u32 = UNIV_SQL_ADD_COL_DEFAULT - 1;
pub const UNIV_MULTI_VALUE_ARRAY_MARKER: u32 = UNIV_NO_INDEX_VALUE - 1;
/// Length of a column dropped instantly before the record was written.
pub const UNIV_SQL_INSTANT_DROP_COL: u32 = UNIV_MULTI_VALUE_ARRAY_MARKER - 1;
pub const UNIV_EXTERN_STORAGE_FIELD: u32 = UNIV_SQL_NULL - UNIV_PAGE_SIZE_ORIG as u32;

pub const MAX_KEY_LENGTH: usize = 3072;

static SRV_PAGE_SIZE_SHIFT: AtomicU32 = AtomicU32::new(UNIV_PAGE_SIZE_SHIFT_ORIG);

/// `innodb_page_size`. One value for the whole instance, as in MySQL.
#[inline]
pub fn srv_page_size() -> usize {
    1 << SRV_PAGE_SIZE_SHIFT.load(Ordering::Relaxed)
}

/// Set once, before the first file is opened. False if `size` is not a power of two between 4 KiB and 64 KiB.
pub fn srv_page_size_set(size: usize) -> bool {
    if !size.is_power_of_two() || !(UNIV_PAGE_SIZE_MIN..=UNIV_PAGE_SIZE_MAX).contains(&size) {
        return false;
    }
    SRV_PAGE_SIZE_SHIFT.store(size.trailing_zeros(), Ordering::Relaxed);
    true
}

#[inline]
pub const fn UT_BITS_IN_BYTES(b: usize) -> usize {
    b.div_ceil(8)
}

/// Address of a page: tablespace and page number.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
pub struct page_id_t {
    pub space: space_id_t,
    pub page_no: page_no_t,
}

impl page_id_t {
    #[inline]
    pub const fn new(space: space_id_t, page_no: page_no_t) -> Self {
        page_id_t { space, page_no }
    }

    /// The value the page hash is keyed by.
    #[inline]
    pub const fn hash(self) -> u64 {
        ((self.space as u64) << 20)
            .wrapping_add(self.space as u64)
            .wrapping_add(self.page_no as u64)
    }
}

impl std::fmt::Display for page_id_t {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "[page id: space={}, page number={}]", self.space, self.page_no)
    }
}

/// `ib::fatal`
pub fn ib_fatal(text: &str) -> ! {
    eprintln!("InnoDB: {text}");
    std::process::abort()
}

/// A thread of the engine: a panic in it ends the process, as `ut_a` does.
pub fn ib_thread(body: impl FnOnce()) {
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(body)).is_err() {
        ib_fatal("a background thread has failed");
    }
}
