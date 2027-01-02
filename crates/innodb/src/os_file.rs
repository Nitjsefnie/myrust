// Copyright (c) 2019, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/os/file.cc, storage/innobase/os/os0file.cc (os_file_compress_page).
//! Pages of `COMPRESSION='zlib'` and `'lz4'`: they are compressed where they are written, as many blocks of the file system as
//! that saves become a hole in the file, and who reads them gets the page as it was.

use std::sync::atomic::Ordering::Relaxed;

use crate::db0err::*;
use crate::fil0types::*;
use crate::mach0data::*;
use crate::page0zip::*;
use crate::univ::*;
use crate::ut0mem::*;

/// `Compression::Type`
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
#[repr(u8)]
pub enum Compression {
    #[default]
    NONE = 0,
    ZLIB,
    LZ4,
}

const FIL_PAGE_VERSION_1: u8 = 1;
const FIL_PAGE_VERSION_2: u8 = 2;

impl Compression {
    pub fn from_number(n: u8) -> Option<Self> {
        match n {
            0 => Some(Self::NONE),
            1 => Some(Self::ZLIB),
            2 => Some(Self::LZ4),
            _ => None,
        }
    }

    /// `Compression::check`: what the option of a table names; `None` if that is nothing InnoDB knows
    pub fn check(algorithm: &[u8]) -> Option<Self> {
        match algorithm.to_ascii_lowercase().as_slice() {
            b"" | b"none" => Some(Self::NONE),
            b"zlib" => Some(Self::ZLIB),
            b"lz4" => Some(Self::LZ4),
            _ => None,
        }
    }
}

pub fn is_compressed_page(page: &[u8]) -> bool {
    fil_page_get_type(page) == FIL_PAGE_COMPRESSED
}

/// `os_file_compress_page`: what is to be written for the page, full blocks; `None` if that saves no block.
pub fn os_file_compress_page(algorithm: Compression, block_size: usize, src: &[u8]) -> Option<aligned_buf_t> {
    let page_type = fil_page_get_type(src);
    if page_type == FIL_PAGE_RTREE || algorithm == Compression::NONE || src.len() < block_size * 2 {
        return None;
    }
    let out_len = src.len() - (FIL_PAGE_DATA + block_size);
    let content = &src[FIL_PAGE_DATA..];
    let mut dst = aligned_buf_t::new(src.len());
    let out = &mut dst[FIL_PAGE_DATA..FIL_PAGE_DATA + out_len];
    let len = match algorithm {
        Compression::ZLIB => zlib_compress(content, out, page_zip_level.load(Relaxed) as u32)?,
        _ => lz4_flex::block::compress_into(content, out).ok().filter(|n| *n < out_len)?,
    };
    dst[..FIL_PAGE_DATA].copy_from_slice(&src[..FIL_PAGE_DATA]);
    mach_write_to_2(&mut dst, FIL_PAGE_TYPE, FIL_PAGE_COMPRESSED.into());
    dst[FIL_PAGE_VERSION] = FIL_PAGE_VERSION_2;
    dst[FIL_PAGE_ALGORITHM_V1] = algorithm as u8;
    mach_write_to_2(&mut dst, FIL_PAGE_ORIGINAL_TYPE_V1, page_type.into());
    mach_write_to_2(&mut dst, FIL_PAGE_ORIGINAL_SIZE_V1, content.len());
    mach_write_to_2(&mut dst, FIL_PAGE_COMPRESS_SIZE_V1, len);
    let end = FIL_PAGE_DATA + len;
    let upto = end.next_multiple_of(block_size);
    dst[end..upto].fill(0);
    Some(aligned_copy(&dst[..upto]))
}

/// `Compression::deserialize`: a compressed page becomes what it was; another one stays as it is.
pub fn os_file_decompress_page(page: &mut [u8]) -> DbResult<()> {
    if !is_compressed_page(page) {
        return Ok(());
    }
    let (size, len) = (
        mach_read_from_2(page, FIL_PAGE_ORIGINAL_SIZE_V1),
        mach_read_from_2(page, FIL_PAGE_COMPRESS_SIZE_V1),
    );
    if !matches!(page[FIL_PAGE_VERSION], FIL_PAGE_VERSION_1 | FIL_PAGE_VERSION_2)
        || size < UNIV_PAGE_SIZE_MIN - (FIL_PAGE_DATA + 8)
        || FIL_PAGE_DATA + size > page.len()
        || FIL_PAGE_DATA + len > page.len()
    {
        return Err(dberr_t::DB_CORRUPTION);
    }
    let mut dst = vec![0; size];
    let from = &page[FIL_PAGE_DATA..FIL_PAGE_DATA + len];
    let done = match Compression::from_number(page[FIL_PAGE_ALGORITHM_V1]) {
        Some(Compression::ZLIB) => zlib_uncompress(from, &mut dst),
        Some(Compression::LZ4) => lz4_flex::block::decompress_into(from, &mut dst).ok(),
        _ => return Err(dberr_t::DB_UNSUPPORTED),
    };
    let n = done.ok_or(dberr_t::DB_IO_DECOMPRESS_FAIL)?;
    page[FIL_PAGE_DATA..FIL_PAGE_DATA + n].copy_from_slice(&dst[..n]);
    let page_type = mach_read_from_2(page, FIL_PAGE_ORIGINAL_TYPE_V1);
    mach_write_to_2(page, FIL_PAGE_TYPE, page_type);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let mut page = aligned_buf_t::new(16384);
        for (i, b) in page.iter_mut().enumerate() {
            *b = (i / 50) as u8;
        }
        mach_write_to_2(&mut page, FIL_PAGE_TYPE, FIL_PAGE_INDEX.into());
        for algorithm in [Compression::ZLIB, Compression::LZ4] {
            let out = os_file_compress_page(algorithm, 4096, &page).expect("it has little in it");
            assert!(out.len() < 16384 && out.len().is_multiple_of(4096) && is_compressed_page(&out));
            let mut back = aligned_buf_t::new(16384);
            back[..out.len()].copy_from_slice(&out);
            os_file_decompress_page(&mut back).unwrap();
            assert_eq!(back[FIL_PAGE_DATA..], page[FIL_PAGE_DATA..]);
            assert_eq!(back[..FIL_PAGE_VERSION], page[..FIL_PAGE_VERSION]);
        }
        let mut x = 1u32;
        page[FIL_PAGE_DATA..].fill_with(|| {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (x >> 24) as u8
        });
        for algorithm in [Compression::ZLIB, Compression::LZ4] {
            assert!(os_file_compress_page(algorithm, 4096, &page).is_none());
        }
        assert_eq!(Compression::check(b"ZLIB"), Some(Compression::ZLIB));
        assert_eq!(Compression::check(b"zstd"), None);
    }
}
