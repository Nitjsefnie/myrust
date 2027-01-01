// Copyright (c) 1995, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/buf/checksum.cc, storage/innobase/include/buf0checksum.h.
//! The checksums at both ends of a page.

use crate::fil0types::*;
use crate::mach0data::*;
use crate::ut0crc32::*;

pub const BUF_NO_CHECKSUM_MAGIC: u32 = 0xDEAD_BEEF;

/// `innodb_checksum_algorithm`
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum srv_checksum_algorithm_t {
    #[default]
    CRC32,
    STRICT_CRC32,
    INNODB,
    STRICT_INNODB,
    NONE,
    STRICT_NONE,
}

impl srv_checksum_algorithm_t {
    pub fn name(self) -> &'static str {
        match self {
            Self::CRC32 => "crc32",
            Self::STRICT_CRC32 => "strict_crc32",
            Self::INNODB => "innodb",
            Self::STRICT_INNODB => "strict_innodb",
            Self::NONE => "none",
            Self::STRICT_NONE => "strict_none",
        }
    }
}

fn parts(page: &[u8]) -> (&[u8], &[u8]) {
    (
        &page[FIL_PAGE_OFFSET..FIL_PAGE_FILE_FLUSH_LSN],
        &page[FIL_PAGE_DATA..page.len() - FIL_PAGE_END_LSN_OLD_CHKSUM],
    )
}

pub fn buf_calc_page_crc32(page: &[u8]) -> u32 {
    let (a, b) = parts(page);
    ut_crc32(a) ^ ut_crc32(b)
}

fn buf_calc_page_crc32_legacy(page: &[u8]) -> u32 {
    let (a, b) = parts(page);
    ut_crc32_legacy_big_endian(a) ^ ut_crc32_legacy_big_endian(b)
}

pub fn buf_calc_page_new_checksum(page: &[u8]) -> u32 {
    let (a, b) = parts(page);
    hash_binary_ib(a).wrapping_add(hash_binary_ib(b))
}

pub fn buf_calc_page_old_checksum(page: &[u8]) -> u32 {
    hash_binary_ib(&page[..FIL_PAGE_FILE_FLUSH_LSN])
}

/// `BlockReporter::calc_zip_checksum`, of a page of a compressed table as it lies in the file
pub fn page_zip_calc_crc32(data: &[u8]) -> u32 {
    let parts = [
        &data[FIL_PAGE_OFFSET..FIL_PAGE_LSN],
        &data[FIL_PAGE_TYPE..FIL_PAGE_TYPE + 2],
        &data[FIL_PAGE_SPACE_ID..],
    ];
    parts.into_iter().fold(0, |sum, part| sum ^ ut_crc32(part))
}

/// The same as `innodb` has it: adler32
fn page_zip_calc_adler(data: &[u8]) -> u32 {
    let parts = [
        &data[FIL_PAGE_OFFSET..FIL_PAGE_LSN],
        &data[FIL_PAGE_TYPE..FIL_PAGE_TYPE + 2],
        &data[FIL_PAGE_SPACE_ID..],
    ];
    // MySQL begins with 0, not with 1.
    let (mut a, mut b) = (0u32, 0u32);
    for &byte in parts.into_iter().flatten() {
        a = (a + u32::from(byte)) % 65521;
        b = (b + a) % 65521;
    }
    b << 16 | a
}

/// `BlockReporter::verify_zip_checksum`
pub fn page_zip_verify_checksum(data: &[u8]) -> bool {
    let stored = mach_read_from_4(data, FIL_PAGE_SPACE_OR_CHKSUM);
    if stored == 0 && mach_read_from_8(data, FIL_PAGE_LSN) == 0 {
        return data.iter().all(|&b| b == 0);
    }
    stored == page_zip_calc_crc32(data) || stored == BUF_NO_CHECKSUM_MAGIC || stored == page_zip_calc_adler(data)
}

/// Whether a page as read from its file is damaged. A page of zeros is a page never written.
pub fn buf_page_is_corrupted(page: &[u8], algo: srv_checksum_algorithm_t) -> bool {
    use srv_checksum_algorithm_t::*;
    let end = page.len() - FIL_PAGE_END_LSN_OLD_CHKSUM;
    if matches!(
        fil_page_get_type(page),
        FIL_PAGE_ENCRYPTED | FIL_PAGE_COMPRESSED_AND_ENCRYPTED | FIL_PAGE_ENCRYPTED_RTREE
    ) || page[FIL_PAGE_LSN + 4..FIL_PAGE_LSN + 8] != page[end + 4..]
    {
        return true;
    }
    if algo == NONE {
        return false;
    }
    let field1 = mach_read_from_4(page, FIL_PAGE_SPACE_OR_CHKSUM);
    let field2 = mach_read_from_4(page, end);
    if field1 == 0 && field2 == 0 && mach_read_from_8(page, FIL_PAGE_LSN) == 0 {
        return page[..FIL_PAGE_FILE_FLUSH_LSN].iter().any(|&b| b != 0)
            || page[FIL_PAGE_SPACE_ID..].iter().any(|&b| b != 0);
    }
    let crc32 = || field1 == field2 && (field1 == buf_calc_page_crc32(page));
    let legacy = || field1 == field2 && field1 == buf_calc_page_crc32_legacy(page);
    let none = || field1 == field2 && field1 == BUF_NO_CHECKSUM_MAGIC;
    let innodb = || {
        (field2 == mach_read_from_4(page, FIL_PAGE_LSN) || field2 == buf_calc_page_old_checksum(page))
            && (field1 == 0 || field1 == buf_calc_page_new_checksum(page))
    };
    !match algo {
        INNODB | STRICT_INNODB => innodb() || none() || crc32() || legacy(),
        _ => crc32() || none() || innodb() || legacy(),
    }
}

/// `buf_flush_init_for_writing` of a compressed page: `frame` is what is in memory of a page that has no compressed form.
pub fn buf_flush_init_zip_for_writing(data: &mut [u8], newest_lsn: u64) {
    mach_write_to_8(data, FIL_PAGE_LSN, newest_lsn);
    let checksum = page_zip_calc_crc32(data);
    mach_write_to_4(data, FIL_PAGE_SPACE_OR_CHKSUM, checksum);
}

/// `buf_flush_init_for_writing` for an uncompressed page: the LSN and the checksums, in a copy about to be written.
pub fn buf_flush_init_for_writing(page: &mut [u8], newest_lsn: u64, algo: srv_checksum_algorithm_t, skip: bool) {
    use srv_checksum_algorithm_t::*;
    let end = page.len() - FIL_PAGE_END_LSN_OLD_CHKSUM;
    mach_write_to_8(page, FIL_PAGE_LSN, newest_lsn);
    mach_write_to_8(page, end, newest_lsn);
    if skip {
        mach_write_to_4(page, FIL_PAGE_SPACE_OR_CHKSUM, BUF_NO_CHECKSUM_MAGIC);
        mach_write_to_4(page, end, BUF_NO_CHECKSUM_MAGIC);
        return;
    }
    let checksum = match algo {
        CRC32 | STRICT_CRC32 => buf_calc_page_crc32(page),
        INNODB | STRICT_INNODB => {
            // The old checksum covers the field the new one is stored in.
            let new = buf_calc_page_new_checksum(page);
            mach_write_to_4(page, FIL_PAGE_SPACE_OR_CHKSUM, new);
            buf_calc_page_old_checksum(page)
        }
        NONE | STRICT_NONE => BUF_NO_CHECKSUM_MAGIC,
    };
    if !matches!(algo, INNODB | STRICT_INNODB) {
        mach_write_to_4(page, FIL_PAGE_SPACE_OR_CHKSUM, checksum);
    }
    mach_write_to_4(page, end, checksum);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_then_check() {
        use srv_checksum_algorithm_t::*;
        for algo in [CRC32, INNODB, NONE] {
            let mut p: Vec<u8> = (0..16384u32).map(|i| (i % 251) as u8).collect();
            fil_page_set_type(&mut p, FIL_PAGE_INDEX);
            buf_flush_init_for_writing(&mut p, 0x1234_5678_9ABC, algo, false);
            for check in [CRC32, INNODB, STRICT_NONE] {
                assert!(!buf_page_is_corrupted(&p, check), "{algo:?} {check:?}");
            }
            if algo != NONE {
                p[5000] ^= 1;
                assert!(buf_page_is_corrupted(&p, CRC32));
            }
        }
        assert!(!buf_page_is_corrupted(&vec![0; 16384], CRC32));
    }
}
