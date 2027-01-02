// Copyright (c) 2005, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/page/page0zip.cc, storage/innobase/page/zipdecompress.cc,
// storage/innobase/include/page0zip.h, storage/innobase/include/page0zip.ic.
//! Index pages of `ROW_FORMAT=COMPRESSED`. Each is there twice: as an ordinary page, and as it goes to the disk, a
//! [`page_zip_des_t`]. That one has, from the front: the page header; a zlib stream with the lengths of the fields and the
//! records; the modification log, records that were written since the page was compressed; and from the back: the dense
//! directory, two bytes for each record in the heap; then what changes often and is not compressed: node pointers, or
//! `DB_TRX_ID` and `DB_ROLL_PTR`, and the references to external values.
//!
//! Whoever changes a record calls the function here that does the same to the compressed page.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Instant;

use miniz_oxide::DataFormat;
use miniz_oxide::deflate::core::{CompressorOxide, TDEFLFlush, TDEFLStatus, compress};
use miniz_oxide::inflate::TINFLStatus;
use miniz_oxide::inflate::core::inflate_flags::*;
use miniz_oxide::inflate::core::{DecompressorOxide, decompress};
use parking_lot::Mutex;

use crate::data0data::*;
use crate::data0type::*;
use crate::dict0dict::*;
use crate::dict0mem::*;
use crate::fil0types::*;
use crate::mach0data::*;
use crate::mtr0log::*;
use crate::mtr0types::*;
use crate::page0page::*;
use crate::rem0rec::*;
use crate::univ::*;
use crate::ut0mem::aligned_copy;

/// Start of the zlib stream of records: behind the infimum and the supremum
pub const PAGE_ZIP_START: usize = PAGE_NEW_SUPREMUM_END;
pub const PAGE_ZIP_DIR_SLOT_SIZE: usize = 2;
const PAGE_ZIP_DIR_SLOT_MASK: usize = 0x3FFF;
const PAGE_ZIP_DIR_SLOT_OWNED: usize = 0x4000;
const PAGE_ZIP_DIR_SLOT_DEL: usize = 0x8000;
const TRX_ROLL_LEN: usize = DATA_TRX_ID_LEN + DATA_ROLL_PTR_LEN;
/// What a record of a clustered leaf has behind the modification log
pub const PAGE_ZIP_CLUST_LEAF_SLOT_SIZE: usize = PAGE_ZIP_DIR_SLOT_SIZE + TRX_ROLL_LEN;
pub const PAGE_ZIP_SSIZE_MAX: usize = 5;
const EXTERN: usize = BTR_EXTERN_FIELD_REF_SIZE;

/// The compressed page that belongs to a block. Who may change the page has it alone: the mutex is there for the borrow checker.
pub type zip_ref = Arc<Mutex<page_zip_des_t>>;

/// A compressed page
#[derive(Clone, Debug, Default)]
pub struct page_zip_des_t {
    pub data: Vec<u8>,
    /// End of the modification log
    pub m_end: usize,
    /// References to external values on the page
    pub n_blobs: usize,
    /// The modification log has something.
    pub m_nonempty: bool,
    /// The page before and after it was reorganized, each time, until the caller has moved the locks
    pub reorganized: Vec<[Vec<u8>; 2]>,
}

/// `page_zip_stat_t`
#[derive(Clone, Copy, Debug, Default)]
pub struct page_zip_stat_t {
    pub compressed: u64,
    pub compressed_ok: u64,
    pub decompressed: u64,
    /// Microseconds
    pub compress_time: u64,
    pub decompress_time: u64,
}

/// By size of the page, and if `srv_cmp_per_index_enabled` by tablespace and index
pub static page_zip_stat: Mutex<[page_zip_stat_t; PAGE_ZIP_SSIZE_MAX]> = Mutex::new(
    [page_zip_stat_t {
        compressed: 0,
        compressed_ok: 0,
        decompressed: 0,
        compress_time: 0,
        decompress_time: 0,
    }; PAGE_ZIP_SSIZE_MAX],
);
pub static page_zip_stat_per_index: Mutex<BTreeMap<(space_id_t, index_id_t), page_zip_stat_t>> =
    Mutex::new(BTreeMap::new());
/// `innodb_cmp_per_index_enabled`, `innodb_compression_level`
pub static srv_cmp_per_index_enabled: AtomicU64 = AtomicU64::new(0);
pub static page_zip_level: AtomicU64 = AtomicU64::new(6);

fn count(zip_size: usize, of: (space_id_t, index_id_t), f: impl Fn(&mut page_zip_stat_t)) {
    f(&mut page_zip_stat.lock()[page_size_to_ssize(zip_size) - 1]);
    if srv_cmp_per_index_enabled.load(Relaxed) != 0 {
        f(page_zip_stat_per_index.lock().entry(of).or_default());
    }
}

/// `page_zip_set_size`: how often 512 is doubled
pub fn page_size_to_ssize(zip_size: usize) -> usize {
    zip_size.ilog2() as usize - 9
}

impl page_zip_des_t {
    pub fn new(zip_size: usize) -> Self {
        page_zip_des_t {
            data: vec![0; zip_size],
            ..Default::default()
        }
    }

    /// Of `fsp_init_file_page_low`: a page without contents
    pub fn init(&mut self, page: &[u8]) {
        *self = Self::new(self.size());
        for at in [FIL_PAGE_OFFSET, FIL_PAGE_SPACE_ID] {
            self.data[at..at + 4].copy_from_slice(&page[at..at + 4]);
        }
    }

    /// `page_zip_get_size`
    #[inline]
    pub fn size(&self) -> usize {
        self.data.len()
    }

    fn n_dense(&self) -> usize {
        page_dir_get_n_heap(&self.data) - PAGE_HEAP_NO_USER_LOW
    }

    /// `page_zip_dir_start`: where the dense directory ends towards the front
    fn dir_start(&self) -> usize {
        self.size() - self.n_dense() * PAGE_ZIP_DIR_SLOT_SIZE
    }

    /// `page_zip_dir_user_size`, as an offset: the slots from here on are of records that are in the list
    fn dir_user(&self) -> usize {
        self.size() - page_get_n_recs(&self.data) * PAGE_ZIP_DIR_SLOT_SIZE
    }

    /// `page_zip_dir_get`
    fn dir_get(&self, slot: usize) -> usize {
        mach_read_from_2(&self.data, self.size() - PAGE_ZIP_DIR_SLOT_SIZE * (slot + 1))
    }

    /// `page_zip_dir_find_low`
    fn dir_find_low(&self, mut slot: usize, end: usize, rec: usize) -> Option<usize> {
        while slot < end {
            if mach_read_from_2(&self.data, slot) & PAGE_ZIP_DIR_SLOT_MASK == rec {
                return Some(slot);
            }
            slot += PAGE_ZIP_DIR_SLOT_SIZE;
        }
        None
    }

    /// `page_zip_dir_find`: the slot of a record in the list
    fn dir_find(&self, rec: usize) -> usize {
        self.dir_find_low(self.dir_user(), self.size(), rec)
            .expect("the record is in the directory of the compressed page")
    }

    /// `page_zip_dir_find_free`: that of a deleted one
    fn dir_find_free(&self, rec: usize) -> Option<usize> {
        self.dir_find_low(self.dir_start(), self.dir_user(), rec)
    }

    /// Where `DB_TRX_ID`, or the node pointer if `size` is 4, of the record with this number in the heap lies
    fn stored_at(&self, heap_no: usize, size: usize) -> usize {
        self.dir_start() - (heap_no - 1) * size
    }

    /// `page_zip_get_trailer_len`
    fn trailer_len(&self, is_clust: bool) -> usize {
        let slot = if !page_is_leaf(&self.data) {
            PAGE_ZIP_DIR_SLOT_SIZE + REC_NODE_PTR_SIZE
        } else if is_clust {
            PAGE_ZIP_CLUST_LEAF_SLOT_SIZE
        } else {
            PAGE_ZIP_DIR_SLOT_SIZE
        };
        self.n_dense() * slot + self.n_blobs * EXTERN
    }
}

/// `page_zip_max_ins_size`: bytes that a record may have to fit the modification log
pub fn page_zip_max_ins_size(zip: &page_zip_des_t, is_clust: bool) -> isize {
    let trailer = zip.trailer_len(is_clust) + PAGE_ZIP_DIR_SLOT_SIZE;
    zip.size() as isize - trailer as isize - zip.m_end as isize - (REC_N_NEW_EXTRA_BYTES - 2) as isize
}

/// `page_zip_available`: whether `length` more bytes of a record, or of a new one, fit the modification log
pub fn page_zip_available(zip: &page_zip_des_t, is_clust: bool, length: usize, create: bool) -> bool {
    let trailer = zip.trailer_len(is_clust) + if create { PAGE_ZIP_DIR_SLOT_SIZE } else { 0 };
    length - (REC_N_NEW_EXTRA_BYTES - 2) + trailer + zip.m_end < zip.size()
}

/// `compressBound`
fn compress_bound(n: usize) -> usize {
    n + (n >> 12) + (n >> 14) + (n >> 25) + 13
}

/// `page_zip_empty_size`: the largest record that surely fits an empty page
pub fn page_zip_empty_size(n_fields: usize, zip_size: usize) -> usize {
    let used = PAGE_DATA + PAGE_ZIP_CLUST_LEAF_SLOT_SIZE + 1 + 1 - REC_N_NEW_EXTRA_BYTES;
    zip_size.saturating_sub(used + compress_bound(2 * (n_fields + 1)))
}

/// `page_zip_rec_needs_ext`
pub fn page_zip_rec_needs_ext(rec_size: usize, comp: bool, n_fields: usize, zip_size: usize) -> bool {
    if rec_size >= REC_MAX_DATA_SIZE {
        return true;
    }
    let half = page_get_free_space_of_empty(srv_page_size(), comp || zip_size != 0) / 2;
    zip_size != 0 && rec_size - (REC_N_NEW_EXTRA_BYTES - 2 - 1) >= page_zip_empty_size(n_fields, zip_size)
        || rec_size >= half
}

/// `page_zip_is_too_big`: two node pointers with the key of this record would not fit a page.
pub fn page_zip_is_too_big(index: &dict_index_t, entry: &dtuple_t, zip_size: usize) -> bool {
    let free = page_zip_empty_size(index.n_fields, zip_size);
    let n = index.n_unique_in_tree_nonleaf();
    if free == 0 || entry.fields.len() < n {
        return free == 0;
    }
    let key_size = rec_get_converted_size_comp_prefix(index, entry, n);
    REC_NODE_PTR_SIZE + key_size - (REC_N_NEW_EXTRA_BYTES - 2) > (free - 1) / 2
}

/// `page_zip_fixed_field_encode`
fn push_number(buf: &mut Vec<u8>, val: usize) {
    if val >= 126 {
        buf.push((0x80 | val >> 8) as u8);
    }
    buf.push(val as u8);
}

/// `page_zip_fields_encode`: what finding the fields of a record needs of the index. Fields of fixed length without NULL that
/// stand together are one. `trx_id_pos`: of a clustered leaf. At the end stands its number, 0 for another leaf, and for other pages how
/// many fields can be NULL.
fn page_zip_fields_encode(n: usize, index: &dict_index_t, is_leaf: bool, trx_id_pos: Option<usize>) -> Vec<u8> {
    let mut buf = Vec::with_capacity(2 * (n + 1));
    let (mut col, mut trx_id_col, mut fixed_sum) = (0, 0, 0);
    for i in 0..n {
        let field = index.get_field(i);
        let not_null = !field.col.is_nullable();
        let mut end_sum = |buf: &mut Vec<u8>, fixed_sum: &mut usize| {
            if *fixed_sum != 0 {
                push_number(buf, *fixed_sum << 1 | 1);
                *fixed_sum = 0;
                col += 1;
            }
        };
        let fixed_len = field.fixed_len as usize;
        if fixed_len == 0 {
            end_sum(&mut buf, &mut fixed_sum);
            let big = if field.col.typ.is_big() { 0x7E } else { 0 };
            buf.push(big | u8::from(not_null));
            col += 1;
        } else if not_null {
            if fixed_sum + fixed_len > DICT_MAX_FIXED_COL_LEN {
                end_sum(&mut buf, &mut fixed_sum);
            }
            if i != 0 && Some(i) == trx_id_pos {
                end_sum(&mut buf, &mut fixed_sum);
                trx_id_col = col;
                fixed_sum = fixed_len;
            } else {
                fixed_sum += fixed_len;
            }
        } else {
            end_sum(&mut buf, &mut fixed_sum);
            push_number(&mut buf, fixed_len << 1);
            col += 1;
        }
    }
    if fixed_sum != 0 {
        push_number(&mut buf, fixed_sum << 1 | 1);
    }
    let last = if is_leaf { trx_id_col } else { index.n_nullable };
    if last >= 128 {
        buf.push((0x80 | last >> 8) as u8);
    }
    buf.push(last as u8);
    buf
}

/// A record of the heap: its origin, and whether it is deleted
type HeapRec = (usize, bool);

/// `page_zip_dir_encode`: writes the dense directory from the end of `to` and returns the records in the order of the heap.
fn page_zip_dir_encode(page: &[u8], to: &mut [u8]) -> Vec<HeapRec> {
    let n_dense = page_dir_get_n_heap(page) - PAGE_HEAP_NO_USER_LOW;
    let (size, mut slot) = (to.len(), 0);
    let mut recs: Vec<HeapRec> = vec![(0, false); n_dense];
    let mut add = |rec: usize, bits: usize, free: bool| {
        slot += 1;
        mach_write_to_2(to, size - PAGE_ZIP_DIR_SLOT_SIZE * slot, rec | bits);
        let of = &mut recs[rec_get_heap_no(page, rec, true) - PAGE_HEAP_NO_USER_LOW];
        assert_eq!(of.0, 0, "two records have the same number in the heap");
        *of = (rec, free);
    };
    let mut rec = page_rec_get_next(page, PAGE_NEW_INFIMUM);
    while rec != PAGE_NEW_SUPREMUM {
        let mut bits = 0;
        if rec_get_n_owned(page, rec, true) != 0 {
            bits |= PAGE_ZIP_DIR_SLOT_OWNED;
        }
        if rec_get_deleted_flag(page, rec, true) {
            bits |= PAGE_ZIP_DIR_SLOT_DEL;
        }
        add(rec, bits, false);
        rec = page_rec_get_next(page, rec);
    }
    let mut free = page_header_get_field(page, PAGE_FREE);
    while free != 0 {
        add(free, 0, true);
        free = rec_get_next_offs(page, free, true);
    }
    assert_eq!(slot, n_dense, "the lists of the page have all records");
    recs
}

thread_local! {
    /// Both are large: a thread keeps them.
    static COMPRESSOR: RefCell<Box<CompressorOxide>> = RefCell::new(Box::default());
    static DECOMPRESSOR: RefCell<Box<DecompressorOxide>> = RefCell::new(Box::default());
}

/// Compresses the two pieces with a full flush between them; `None` if they become longer than `room`.
fn deflate(fields: &[u8], records: &[u8], level: u32, room: usize) -> Option<Vec<u8>> {
    COMPRESSOR.with_borrow_mut(|c| {
        c.reset();
        c.set_format_and_level(DataFormat::Zlib, level as u8);
        let mut out = vec![0; room];
        let (status, taken, first) = compress(c, fields, &mut out, TDEFLFlush::Full);
        if status != TDEFLStatus::Okay || taken != fields.len() || first == room {
            return None;
        }
        let (status, _, second) = compress(c, records, &mut out[first..], TDEFLFlush::Finish);
        if status != TDEFLStatus::Done {
            return None;
        }
        out.truncate(first + second);
        // The window is as large as a page: MySQL's zlib refuses a larger one, and no distance can exceed it.
        let cmf = (srv_page_size().ilog2() as usize - 8) << 4 | 8;
        let flg = out[1] as usize & 0xC0;
        out[0] = cmf as u8;
        out[1] = (flg + 31 - (cmf << 8 | flg) % 31) as u8;
        Some(out)
    })
}

/// `page_zip_compress`; false, and nothing changed, if the page does not fit.
pub fn page_zip_compress(
    zip: &mut page_zip_des_t,
    page: &[u8],
    index: &dict_index_t,
    level: u32,
    log: &mut mlog_t,
) -> bool {
    let begun = Instant::now();
    let (size, of) = (zip.size(), (index.space, index.id));
    count(size, of, |s| s.compressed += 1);
    let done = page_zip_compress_low(zip, page, index, level);
    let time = begun.elapsed().as_micros() as u64;
    count(size, of, |s| {
        s.compress_time += time;
        s.compressed_ok += u64::from(done);
    });
    if page_is_leaf(page) {
        dict_index_zip_done(index, done);
    }
    if done {
        page_zip_compress_write_log(zip, page, index, log);
    }
    done
}

fn page_zip_compress_low(zip: &mut page_zip_des_t, page: &[u8], index: &dict_index_t, level: u32) -> bool {
    assert!(page_is_comp(page) && fil_page_index_page_check(page));
    let (size, is_leaf) = (zip.size(), page_is_leaf(page));
    let n_dense = page_dir_get_n_heap(page) - PAGE_HEAP_NO_USER_LOW;
    let trx_id_col = (is_leaf && index.is_clustered()).then(|| index.trx_id_pos());
    let (n_fields, stored_size) = match (is_leaf, trx_id_col) {
        (false, _) => (index.n_unique_in_tree_nonleaf(), REC_NODE_PTR_SIZE),
        (true, Some(_)) => (index.n_fields, TRX_ROLL_LEN),
        (true, None) => (index.n_fields, 0),
    };
    let trailer = n_dense * (PAGE_ZIP_DIR_SLOT_SIZE + stored_size);
    if trailer + 6 >= size - PAGE_DATA - 1 {
        return false;
    }
    let mut data = vec![0; size];
    let recs = page_zip_dir_encode(page, &mut data);
    let storage = size - n_dense * PAGE_ZIP_DIR_SLOT_SIZE;
    let externs = storage - n_dense * stored_size;
    let heap_top = page_header_get_field(page, PAGE_HEAP_TOP);
    let mut input = Vec::with_capacity(heap_top - PAGE_ZIP_START);
    let (mut at, mut n_blobs) = (PAGE_ZIP_START, 0);
    let mut offsets = Offsets::new();
    for (i, &(rec, is_free)) in recs.iter().enumerate() {
        input.extend_from_slice(&page[at..rec - REC_N_NEW_EXTRA_BYTES]);
        at = rec;
        if stored_size == 0 {
            continue;
        }
        // What lies uncompressed is left out.
        let mut skip = |from: usize, len: usize| {
            input.extend_from_slice(&page[at..from]);
            at = from + len;
        };
        rec_get_offsets(page, rec, index, &mut offsets, ULINT_UNDEFINED);
        let to = storage - (i + 1) * stored_size;
        let Some(trx_id_col) = trx_id_col else {
            let from = rec + offsets.data_size() - REC_NODE_PTR_SIZE;
            skip(from, REC_NODE_PTR_SIZE);
            data[to..to + REC_NODE_PTR_SIZE].copy_from_slice(&page[from..from + REC_NODE_PTR_SIZE]);
            continue;
        };
        for n in 0..offsets.n_fields() {
            let (offs, len) = offsets.nth(index, n);
            if n == trx_id_col {
                skip(rec + offs, TRX_ROLL_LEN);
                data[to..to + TRX_ROLL_LEN].copy_from_slice(&page[rec + offs..rec + offs + TRX_ROLL_LEN]);
            } else if offsets.any_extern() && offsets.nth_extern(index, n) {
                let from = rec + offs + len as usize - EXTERN;
                skip(from, EXTERN);
                if is_free {
                    continue;
                }
                n_blobs += 1;
                let Some(to) = externs.checked_sub(n_blobs * EXTERN).filter(|to| *to > PAGE_DATA) else {
                    return false;
                };
                data[to..to + EXTERN].copy_from_slice(&page[from..from + EXTERN]);
            }
        }
    }
    input.extend_from_slice(&page[at..heap_top]);
    let fields = page_zip_fields_encode(n_fields, index, is_leaf, trx_id_col);
    let room = externs - n_blobs * EXTERN - PAGE_DATA - 1;
    let Some(stream) = deflate(&fields, &input, level, room) else {
        return false;
    };
    data[PAGE_DATA..PAGE_DATA + stream.len()].copy_from_slice(&stream);
    data[FIL_PAGE_TYPE..PAGE_DATA].copy_from_slice(&page[FIL_PAGE_TYPE..PAGE_DATA]);
    // LSN, checksum and the place of the page are the block's.
    zip.data[FIL_PAGE_PREV..FIL_PAGE_LSN].copy_from_slice(&page[FIL_PAGE_PREV..FIL_PAGE_LSN]);
    zip.data[FIL_PAGE_TYPE..FIL_PAGE_TYPE + 2].copy_from_slice(&page[FIL_PAGE_TYPE..FIL_PAGE_TYPE + 2]);
    zip.data[FIL_PAGE_DATA..].copy_from_slice(&data[FIL_PAGE_DATA..]);
    zip.m_end = PAGE_DATA + stream.len();
    zip.m_nonempty = false;
    zip.n_blobs = n_blobs;
    true
}

/// `page_zip_compress_write_log`
fn page_zip_compress_write_log(zip: &page_zip_des_t, page: &[u8], index: &dict_index_t, log: &mut mlog_t) {
    let trailer = zip.trailer_len(index.is_clustered());
    let Some(b) = mlog_open(log, page, MLOG_ZIP_PAGE_COMPRESS) else {
        return;
    };
    b.extend_from_slice(&((zip.m_end - FIL_PAGE_TYPE) as u16).to_be_bytes());
    b.extend_from_slice(&(trailer as u16).to_be_bytes());
    b.extend_from_slice(&zip.data[FIL_PAGE_PREV..FIL_PAGE_PREV + 8]);
    b.extend_from_slice(&zip.data[FIL_PAGE_TYPE..zip.m_end]);
    b.extend_from_slice(&zip.data[zip.size() - trailer..]);
}

/// `page_zip_parse_compress`
pub fn page_zip_parse_compress(r: &mut Reader<'_>, page: Option<(&mut [u8], &mut page_zip_des_t)>) -> Option<()> {
    let (size, trailer) = (r.u16()?, r.u16()?);
    let links = r.bytes(8)?;
    let front = r.bytes(size)?;
    let back = r.bytes(trailer)?;
    let Some((page, zip)) = page else { return Some(()) };
    let from_back = zip.size().checked_sub(trailer)?;
    if FIL_PAGE_TYPE + size > from_back {
        return None;
    }
    zip.data[FIL_PAGE_PREV..FIL_PAGE_PREV + 8].copy_from_slice(links);
    zip.data[FIL_PAGE_TYPE..FIL_PAGE_TYPE + size].copy_from_slice(front);
    zip.data[FIL_PAGE_TYPE + size..from_back].fill(0);
    zip.data[from_back..].copy_from_slice(back);
    page_zip_decompress(zip, page, true).then_some(())
}

/// `page_zip_parse_compress_no_data`
pub fn page_zip_parse_compress_no_data(
    r: &mut Reader<'_>,
    page: Option<(&mut [u8], &mut page_zip_des_t)>,
    index: &dict_index_t,
) -> Option<()> {
    let level = r.u8()?;
    let Some((page, zip)) = page else { return Some(()) };
    page_zip_compress(zip, page, index, level.into(), &mut mlog_t::none()).then_some(())
}

/// `page_zip_decompress`: makes the page from the compressed one. `all`: also the parts of the header that changes of the page
/// leave alone. False if it is not in order.
pub fn page_zip_decompress(zip: &mut page_zip_des_t, page: &mut [u8], all: bool) -> bool {
    let begun = Instant::now();
    if page_zip_decompress_low(zip, page, all).is_none() {
        return false;
    }
    let time = begun.elapsed().as_micros() as u64;
    count(zip.size(), (page_get_space_id(page), page_get_index_id(page)), |s| {
        s.decompressed += 1;
        s.decompress_time += time;
    });
    true
}

/// The records as they come out of the stream, and where they go
struct Inflated<'a> {
    data: &'a [u8],
    next_out: usize,
}

impl Inflated<'_> {
    /// Goes on to `end` in the page; false if the stream ends before.
    fn fill(&mut self, page: &mut [u8], end: usize) -> Option<bool> {
        let want = end.checked_sub(self.next_out)?;
        let n = want.min(self.data.len());
        let (now, later) = self.data.split_at(n);
        page.get_mut(self.next_out..self.next_out + n)?.copy_from_slice(now);
        self.data = later;
        self.next_out += n;
        Some(n == want)
    }

    /// Leaves room for what is not in the stream.
    fn skip(&mut self, page: &mut [u8], len: usize) -> Option<()> {
        page.get_mut(self.next_out..self.next_out + len)?.fill(0);
        self.next_out += len;
        Some(())
    }
}

/// `inflate` of the first block, which has the fields, and then of the others. Returns what they say, where in `out` the second
/// begins, and how many bytes the stream has.
fn inflate(from: &[u8], out: &mut Vec<u8>) -> Option<(usize, usize)> {
    DECOMPRESSOR.with_borrow_mut(|d| {
        d.init();
        out.clear();
        out.resize(2 * srv_page_size(), 0);
        let flags = TINFL_FLAG_PARSE_ZLIB_HEADER | TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF;
        let (status, taken, fields) = decompress(d, from, out, 0, flags | TINFL_FLAG_STOP_ON_BLOCK_BOUNDARY);
        if status != TINFLStatus::BlockBoundary {
            return None;
        }
        let (status, rest, records) = decompress(d, &from[taken..], out, fields, flags);
        if status != TINFLStatus::Done {
            return None;
        }
        out.truncate(fields + records);
        Some((fields, taken + rest))
    })
}

/// `page_zip_fields_decode`: an index good for finding the fields of records. Returns also the place of `DB_TRX_ID`, if it is a
/// clustered leaf.
fn page_zip_fields_decode(buf: &[u8], is_leaf: bool, is_spatial: bool) -> Option<(dict_index_t, Option<usize>)> {
    let mut r = Reader::new(buf);
    let mut cols = Vec::new();
    let number = |r: &mut Reader<'_>| {
        let val = usize::from(r.u8()?);
        Some(if val & 0x80 != 0 {
            (true, (val & 0x7F) << 8 | usize::from(r.u8()?))
        } else {
            (false, val)
        })
    };
    let last = loop {
        let (long, val) = number(&mut r)?;
        if r.left() == 0 {
            break val;
        }
        let (mtype, len) = match val {
            _ if long => (DATA_FIXBINARY, val >> 1),
            126.. => (DATA_BINARY, 0x7FFF),
            0..=1 => (DATA_BINARY, 0),
            _ => (DATA_FIXBINARY, val >> 1),
        };
        let prtype = if val & 1 != 0 { DATA_NOT_NULL } else { 0 };
        cols.push(dict_col_t::new("", dtype_t::new(mtype, prtype, len as u32)));
    };
    let n = cols.len();
    if n == 0 || n > REC_MAX_N_FIELDS {
        return None;
    }
    let index = dict_index_build_for_recovery(cols, vec![None; n], n, n, 0, true, false)?;
    let mut index = Arc::into_inner(index)?;
    let mut trx_id_col = None;
    index.typ = 0;
    if !is_leaf {
        if index.n_nullable > last {
            return None;
        }
        index.n_nullable = last;
        index.n_instant_nullable = last;
    } else if last != 0 {
        if last >= n {
            return None;
        }
        index.typ = DICT_CLUSTERED;
        trx_id_col = Some(last);
    }
    if is_spatial {
        index.typ |= DICT_SPATIAL;
    }
    Some((index, trx_id_col))
}

/// `page_zip_dir_decode`: the directory of the page, and the records in the order of their places
fn page_zip_dir_decode(zip: &page_zip_des_t, page: &mut [u8], n_dense: usize) -> Option<Vec<usize>> {
    let n_recs = page_get_n_recs(page);
    if n_recs > n_dense {
        return None;
    }
    let mut recs = Vec::with_capacity(n_dense);
    let size = page.len();
    page[size - PAGE_DIR..].fill(0);
    let mut slot = size - PAGE_DIR - PAGE_DIR_SLOT_SIZE;
    mach_write_to_2(page, slot, PAGE_NEW_INFIMUM);
    slot -= PAGE_DIR_SLOT_SIZE;
    for i in 0..n_dense {
        let offs = zip.dir_get(i);
        let rec = offs & PAGE_ZIP_DIR_SLOT_MASK;
        if i < n_recs {
            if offs & PAGE_ZIP_DIR_SLOT_OWNED != 0 {
                mach_write_to_2(page, slot, rec);
                slot -= PAGE_DIR_SLOT_SIZE;
            }
        } else if offs != rec {
            return None;
        }
        if rec < PAGE_ZIP_START + REC_N_NEW_EXTRA_BYTES {
            return None;
        }
        recs.push(rec);
    }
    mach_write_to_2(page, slot, PAGE_NEW_SUPREMUM);
    if slot != page_dir_get_nth_slot(page, page_dir_get_n_slots(page) - 1) {
        return None;
    }
    recs.sort_unstable();
    Some(recs)
}

/// `page_zip_set_extra_bytes`: links, owners and marks of the records, from the dense directory. `info_bits`: of the first one
fn page_zip_set_extra_bytes(zip: &page_zip_des_t, page: &mut [u8], n_dense: usize, mut info_bits: u8) -> Option<()> {
    let n_recs = page_get_n_recs(page);
    let (mut rec, mut n_owned) = (PAGE_NEW_INFIMUM, 1);
    for i in 0..n_recs {
        let offs = zip.dir_get(i);
        if offs & PAGE_ZIP_DIR_SLOT_DEL != 0 {
            info_bits |= REC_INFO_DELETED_FLAG;
        }
        if offs & PAGE_ZIP_DIR_SLOT_OWNED != 0 {
            info_bits |= n_owned;
            n_owned = 1;
        } else {
            n_owned += 1;
        }
        let next = offs & PAGE_ZIP_DIR_SLOT_MASK;
        rec_set_next_offs(page, rec, true, next);
        rec = next;
        page[rec - REC_N_NEW_EXTRA_BYTES] = info_bits;
        info_bits = 0;
    }
    rec_set_next_offs(page, rec, true, PAGE_NEW_SUPREMUM);
    page[PAGE_NEW_SUPREMUM - REC_N_NEW_EXTRA_BYTES] = n_owned;
    for i in n_recs..n_dense {
        let rec = zip.dir_get(i);
        page[rec - REC_N_NEW_EXTRA_BYTES] = 0;
        let next = if i + 1 == n_dense { 0 } else { zip.dir_get(i + 1) };
        rec_set_next_offs(page, rec, true, next);
    }
    Some(())
}

/// `page_zip_apply_log`: the records that were written since the page was compressed. Returns where the log ends.
#[allow(clippy::too_many_arguments)]
fn page_zip_apply_log(
    log: &[u8],
    page: &mut [u8],
    recs: &[usize],
    trx_id_col: Option<usize>,
    status: u8,
    mut n_heap: usize,
    index: &dict_index_t,
    offsets: &mut Offsets,
) -> Option<usize> {
    let mut r = Reader::new(log);
    loop {
        let begin = log.len() - r.left();
        let mut val = usize::from(r.u8()?);
        if val == 0 {
            return Some(begin);
        }
        if val & 0x80 != 0 {
            val = (val & 0x7F) << 8 | usize::from(r.u8()?);
        }
        let (nth, clear) = ((val >> 1).checked_sub(1)?, val & 1 != 0);
        let rec = *recs.get(nth)?;
        let heap_no = nth + PAGE_HEAP_NO_USER_LOW;
        if heap_no > n_heap || heap_no == n_heap && clear {
            return None;
        }
        n_heap = n_heap.max(heap_no + 1);
        rec_set_heap_no(page, rec, true, heap_no);
        rec_set_status(page, rec, status);
        if clear {
            // `page_zip_clear_rec`
            rec_get_offsets(page, rec, index, offsets, ULINT_UNDEFINED);
            page.get_mut(rec..rec + offsets.data_size())?.fill(0);
            continue;
        }
        let is_node_ptr = status == REC_STATUS_NODE_PTR;
        rec_get_offsets_reverse(&log[log.len() - r.left()..], index, is_node_ptr, offsets);
        let extra = offsets.extra_size() - REC_N_NEW_EXTRA_BYTES;
        let mut to = rec - REC_N_NEW_EXTRA_BYTES;
        for &b in r.bytes(extra)? {
            to -= 1;
            page[to] = b;
        }
        // What lies uncompressed is not in the log.
        let mut at = rec;
        let mut copy = |end: usize, skip: usize| {
            let from = r.bytes(end.checked_sub(at)?)?;
            page.get_mut(at..end)?.copy_from_slice(from);
            at = end + skip;
            Some(())
        };
        let end = rec + offsets.data_size();
        if is_node_ptr {
            copy(end - REC_NODE_PTR_SIZE, REC_NODE_PTR_SIZE)?;
            continue;
        }
        if let Some(trx_id_col) = trx_id_col {
            for n in 0..offsets.n_fields() {
                let (offs, len) = offsets.nth(index, n);
                if n == trx_id_col {
                    if (len as usize) < TRX_ROLL_LEN || offsets.nth_extern(index, n) {
                        return None;
                    }
                    copy(rec + offs, TRX_ROLL_LEN)?;
                } else if offsets.any_extern() && offsets.nth_extern(index, n) {
                    copy((rec + offs + len as usize).checked_sub(EXTERN)?, EXTERN)?;
                }
            }
        }
        copy(end, 0)?;
    }
}

/// `page_zip_decompress_low`, `page_zip_decompress_node_ptrs`, `page_zip_decompress_sec`, `page_zip_decompress_clust`
fn page_zip_decompress_low(zip: &mut page_zip_des_t, page: &mut [u8], all: bool) -> Option<()> {
    let size = zip.size();
    let n_dense = page_dir_get_n_heap(&zip.data).checked_sub(PAGE_HEAP_NO_USER_LOW)?;
    if n_dense * PAGE_ZIP_DIR_SLOT_SIZE >= size {
        return None;
    }
    if all {
        page[..PAGE_DATA].copy_from_slice(&zip.data[..PAGE_DATA]);
    } else {
        page[..FIL_PAGE_TYPE].copy_from_slice(&zip.data[..FIL_PAGE_TYPE]);
        let header = PAGE_HEADER..PAGE_HEADER + PAGE_LEVEL;
        page[header.clone()].copy_from_slice(&zip.data[header]);
    }
    let recs = page_zip_dir_decode(zip, page, n_dense)?;
    page[PAGE_DATA..PAGE_NEW_SUPREMUM_END].copy_from_slice(&infimum_supremum_compact);
    let (is_leaf, is_spatial) = (page_is_leaf(page), fil_page_get_type(page) == FIL_PAGE_RTREE);
    let mut out = Vec::new();
    let (n_fields_bytes, taken) = inflate(&zip.data[PAGE_DATA..size - 1], &mut out)?;
    let (index, trx_id_col) = page_zip_fields_decode(&out[..n_fields_bytes], is_leaf, is_spatial)?;
    let (status, stored_size) = match (is_leaf, trx_id_col) {
        (false, _) => (REC_STATUS_NODE_PTR, REC_NODE_PTR_SIZE),
        (true, Some(_)) => (REC_STATUS_ORDINARY, TRX_ROLL_LEN),
        (true, None) => (REC_STATUS_ORDINARY, 0),
    };
    let heap_top = page_header_get_field(page, PAGE_HEAP_TOP);
    let mut stream = Inflated {
        data: &out[n_fields_bytes..],
        next_out: PAGE_ZIP_START,
    };
    let mut offsets = Offsets::new();
    // Records that came after the page was compressed are in the modification log alone.
    let mut n_heap = PAGE_HEAP_NO_USER_LOW;
    for &rec in &recs {
        if stream.data.is_empty() || !stream.fill(page, rec - REC_N_NEW_EXTRA_BYTES)? {
            break;
        }
        stream.next_out = rec;
        rec_set_heap_no(page, rec, true, n_heap);
        rec_set_status(page, rec, status);
        page[rec - REC_N_NEW_EXTRA_BYTES] = 0;
        n_heap += 1;
        if stored_size == 0 {
            continue;
        }
        rec_get_offsets(page, rec, &index, &mut offsets, ULINT_UNDEFINED);
        let end = rec + offsets.data_size();
        let mut to = |end: usize, skip: usize| {
            stream
                .fill(page, end)?
                .then_some(())
                .and_then(|()| stream.skip(page, skip))
        };
        let Some(trx_id_col) = trx_id_col else {
            to(end - REC_NODE_PTR_SIZE, REC_NODE_PTR_SIZE)?;
            continue;
        };
        for n in 0..offsets.n_fields() {
            let (offs, len) = offsets.nth(&index, n);
            if n == trx_id_col {
                if (len as usize) < TRX_ROLL_LEN || offsets.nth_extern(&index, n) {
                    return None;
                }
                to(rec + offs, TRX_ROLL_LEN)?;
            } else if offsets.any_extern() && offsets.nth_extern(&index, n) {
                to((rec + offs + len as usize).checked_sub(EXTERN)?, EXTERN)?;
            }
        }
        to(end, 0)?;
    }
    if heap_top > page.len() - PAGE_DIR {
        return None;
    }
    stream.fill(page, heap_top.max(stream.next_out))?;
    if !stream.data.is_empty() {
        return None;
    }
    let last_slot = page_dir_get_nth_slot(page, page_dir_get_n_slots(page) - 1);
    page.get_mut(stream.next_out..last_slot)?.fill(0);
    let log = &zip.data[PAGE_DATA + taken..size - n_dense * (PAGE_ZIP_DIR_SLOT_SIZE + stored_size)];
    let n = page_zip_apply_log(log, page, &recs, trx_id_col, status, n_heap, &index, &mut offsets)?;
    zip.m_end = PAGE_DATA + taken + n;
    zip.m_nonempty = n != 0;
    zip.n_blobs = 0;
    if zip.trailer_len(trx_id_col.is_some()) + zip.m_end >= size {
        return None;
    }
    let storage = size - n_dense * PAGE_ZIP_DIR_SLOT_SIZE;
    let mut externs = storage - n_dense * stored_size;
    for (i, &rec) in recs.iter().enumerate().filter(|_| stored_size != 0) {
        rec_get_offsets(page, rec, &index, &mut offsets, ULINT_UNDEFINED);
        let stored = &zip.data[storage - (i + 1) * stored_size..][..stored_size];
        let Some(trx_id_col) = trx_id_col else {
            let end = rec + offsets.data_size();
            page[end - REC_NODE_PTR_SIZE..end].copy_from_slice(stored);
            continue;
        };
        let at = rec + offsets.nth(&index, trx_id_col).0;
        page[at..at + TRX_ROLL_LEN].copy_from_slice(stored);
        if !offsets.any_extern() {
            continue;
        }
        let exists = zip.dir_find_free(rec).is_none();
        for n in (0..offsets.n_fields()).filter(|n| offsets.nth_extern(&index, *n)) {
            let (offs, len) = offsets.nth(&index, n);
            let to = (rec + offs + len as usize).checked_sub(EXTERN)?;
            if exists {
                externs = externs.checked_sub(EXTERN).filter(|e| *e >= zip.m_end)?;
                page[to..to + EXTERN].copy_from_slice(&zip.data[externs..externs + EXTERN]);
                zip.n_blobs += 1;
            } else {
                page[to..to + EXTERN].fill(0);
            }
        }
    }
    let is_first = !is_leaf && mach_read_from_4(page, FIL_PAGE_PREV) == FIL_NULL;
    page_zip_set_extra_bytes(zip, page, n_dense, if is_first { REC_INFO_MIN_REC_FLAG } else { 0 })
}

/// `page_zip_validate`: whether the compressed page says what the page does; what does not fit if not. For debug builds.
pub fn page_zip_validate(zip: &page_zip_des_t, page: &[u8]) -> Result<(), String> {
    let same = |of: std::ops::Range<usize>| zip.data[of.clone()] == page[of];
    if !(same(FIL_PAGE_PREV..FIL_PAGE_LSN) && same(FIL_PAGE_TYPE..FIL_PAGE_TYPE + 2) && same(FIL_PAGE_DATA..PAGE_DATA))
    {
        return Err("the header differs".into());
    }
    let (mut temp_zip, mut temp) = (zip.clone(), vec![0; page.len()]);
    if page_zip_decompress_low(&mut temp_zip, &mut temp, true).is_none() {
        return Err("it cannot be decompressed".into());
    }
    let state = |zip: &page_zip_des_t| (zip.m_end, zip.n_blobs, zip.m_nonempty);
    if state(zip) != state(&temp_zip) {
        return Err(format!("it ends with {:?}, not {:?}", state(zip), state(&temp_zip)));
    }
    if page[PAGE_HEADER..page.len() - FIL_PAGE_DATA_END] == temp[PAGE_HEADER..page.len() - FIL_PAGE_DATA_END] {
        return Ok(());
    }
    let mut out = Vec::new();
    let fields = inflate(&zip.data[PAGE_DATA..zip.size() - 1], &mut out);
    let is_spatial = fil_page_get_type(page) == FIL_PAGE_RTREE;
    let index = fields.and_then(|(n, _)| page_zip_fields_decode(&out[..n], page_is_leaf(page), is_spatial));
    let (index, _) = index.ok_or("its fields cannot be read")?;
    let next = |p: &[u8], rec: usize| Some(rec_get_next_offs(p, rec, true)).filter(|n| *n != 0);
    let free = |p: &[u8]| Some(page_header_get_field(p, PAGE_FREE)).filter(|n| *n != 0);
    let list = |p: &[u8], first: Option<usize>| std::iter::successors(first, |r| next(p, *r)).collect::<Vec<_>>();
    if list(page, free(page)) != list(&temp, free(&temp)) {
        return Err("the free list differs".into());
    }
    let recs = list(page, Some(PAGE_NEW_INFIMUM));
    if recs != list(&temp, Some(PAGE_NEW_INFIMUM)) {
        return Err("the list of records differs".into());
    }
    let mut offsets = Offsets::new();
    for (n, rec) in recs.into_iter().enumerate().filter(|(_, r)| *r > PAGE_NEW_SUPREMUM) {
        rec_get_offsets(page, rec, &index, &mut offsets, ULINT_UNDEFINED);
        let all = rec - offsets.extra_size()..rec + offsets.data_size();
        // `REC_INFO_MIN_REC_FLAG` of the first record is made up, which an R-tree does not have.
        if n == 1 && is_spatial {
            temp[rec - REC_N_NEW_EXTRA_BYTES] = page[rec - REC_N_NEW_EXTRA_BYTES];
        }
        if page[all.clone()] != temp[all] {
            return Err(format!("record {rec} differs"));
        }
    }
    Ok(())
}

/// `page_zip_get_n_prev_extern`: external values of the records that stand before this one in the heap
fn page_zip_get_n_prev_extern(zip: &page_zip_des_t, page: &[u8], rec: usize, index: &dict_index_t) -> usize {
    let heap_no = rec_get_heap_no(page, rec, true);
    let mut left = heap_no - PAGE_HEAP_NO_USER_LOW;
    let (mut n_ext, mut offsets) = (0, Offsets::new());
    for i in 0..page_get_n_recs(&zip.data) {
        if left == 0 {
            break;
        }
        let r = zip.dir_get(i) & PAGE_ZIP_DIR_SLOT_MASK;
        if rec_get_heap_no(page, r, true) < heap_no {
            rec_get_offsets(page, r, index, &mut offsets, ULINT_UNDEFINED);
            n_ext += if offsets.any_extern() { offsets.n_extern() } else { 0 };
            left -= 1;
        }
    }
    n_ext
}

fn set_bit(zip: &mut page_zip_des_t, slot: usize, bit: usize, on: bool) {
    let bit = (bit >> 8) as u8;
    if on {
        zip.data[slot] |= bit;
    } else {
        zip.data[slot] &= !bit;
    }
}

/// `page_zip_write_rec`: the record as it is in the page goes into the modification log. `create`: it is new.
pub fn page_zip_write_rec(
    zip: &mut page_zip_des_t,
    page: &[u8],
    rec: usize,
    index: &dict_index_t,
    offsets: &Offsets,
    create: bool,
) {
    let slot = zip.dir_find(rec);
    set_bit(zip, slot, PAGE_ZIP_DIR_SLOT_DEL, rec_get_deleted_flag(page, rec, true));
    let heap_no = rec_get_heap_no(page, rec, true);
    let mut to = zip.m_end;
    let mut put = |zip: &mut page_zip_des_t, bytes: &[u8]| {
        zip.data[to..to + bytes.len()].copy_from_slice(bytes);
        to += bytes.len();
    };
    if heap_no > 64 {
        put(zip, &[(0x80 | (heap_no - 1) >> 7) as u8]);
    }
    put(zip, &[((heap_no - 1) << 1) as u8]);
    for at in (rec - offsets.extra_size()..rec - REC_N_NEW_EXTRA_BYTES).rev() {
        put(zip, &page[at..=at]);
    }
    let end = rec + offsets.data_size();
    let mut start = rec;
    if !page_is_leaf(page) {
        start = end - REC_NODE_PTR_SIZE;
        put(zip, &page[rec..start]);
        let to = zip.stored_at(heap_no, REC_NODE_PTR_SIZE);
        zip.data[to..to + REC_NODE_PTR_SIZE].copy_from_slice(&page[start..end]);
        start = end;
    } else if index.is_clustered() {
        let trx_id_col = index.trx_id_pos();
        let mut externs = zip.dir_start() - zip.n_dense() * TRX_ROLL_LEN;
        if offsets.any_extern() {
            let n_ext = offsets.n_extern();
            let blob_no = page_zip_get_n_prev_extern(zip, page, rec, index);
            let ext_end = externs - zip.n_blobs * EXTERN;
            externs -= blob_no * EXTERN;
            if create {
                zip.n_blobs += n_ext;
                zip.data.copy_within(ext_end..externs, ext_end - n_ext * EXTERN);
            }
            assert!(blob_no + n_ext <= zip.n_blobs);
        }
        for n in 0..offsets.n_fields() {
            let (offs, len) = offsets.nth(index, n);
            if n == trx_id_col {
                put(zip, &page[start..rec + offs]);
                start = rec + offs + TRX_ROLL_LEN;
                let to = zip.stored_at(heap_no, TRX_ROLL_LEN);
                zip.data[to..to + TRX_ROLL_LEN].copy_from_slice(&page[rec + offs..start]);
            } else if offsets.any_extern() && offsets.nth_extern(index, n) {
                let from = rec + offs + len as usize - EXTERN;
                put(zip, &page[start..from]);
                start = from + EXTERN;
                externs -= EXTERN;
                zip.data[externs..externs + EXTERN].copy_from_slice(&page[from..start]);
            }
        }
    }
    put(zip, &page[start..end]);
    assert_eq!(zip.data[to], 0, "the modification log ran into what lies behind it");
    zip.m_end = to;
    zip.m_nonempty = true;
}

/// `page_zip_write_blob_ptr`: the reference to the external value of field `n` has changed.
pub fn page_zip_write_blob_ptr(
    zip: &mut page_zip_des_t,
    page: &[u8],
    rec: usize,
    index: &dict_index_t,
    offsets: &Offsets,
    n: usize,
    log: &mut mlog_t,
) {
    let before = (0..n).filter(|i| offsets.nth_extern(index, *i)).count();
    let blob_no = page_zip_get_n_prev_extern(zip, page, rec, index) + before;
    assert!(blob_no < zip.n_blobs);
    let to = zip.dir_start() - zip.n_dense() * TRX_ROLL_LEN - (blob_no + 1) * EXTERN;
    let (offs, len) = offsets.nth(index, n);
    let field = rec + offs + len as usize - EXTERN;
    write_stored(zip, page, field, to, EXTERN, MLOG_ZIP_WRITE_BLOB_PTR, log);
}

fn write_stored(
    zip: &mut page_zip_des_t,
    page: &[u8],
    from: usize,
    to: usize,
    len: usize,
    typ: mlog_id_t,
    log: &mut mlog_t,
) {
    zip.data[to..to + len].copy_from_slice(&page[from..from + len]);
    if let Some(b) = mlog_open(log, page, typ) {
        b.extend_from_slice(&(from as u16).to_be_bytes());
        b.extend_from_slice(&(to as u16).to_be_bytes());
        b.extend_from_slice(&page[from..from + len]);
    }
}

/// `page_zip_parse_write_blob_ptr`, `page_zip_parse_write_node_ptr`
pub fn page_zip_parse_write_stored(
    typ: mlog_id_t,
    r: &mut Reader<'_>,
    page: Option<(&mut [u8], &mut page_zip_des_t)>,
) -> Option<()> {
    let is_blob = typ == MLOG_ZIP_WRITE_BLOB_PTR;
    let (from, to) = (r.u16()?, r.u16()?);
    let bytes = r.bytes(if is_blob { EXTERN } else { REC_NODE_PTR_SIZE })?;
    if from < PAGE_ZIP_START {
        return None;
    }
    let Some((page, zip)) = page else { return Some(()) };
    if page_is_leaf(page) != is_blob {
        return None;
    }
    page.get_mut(from..from + bytes.len())?.copy_from_slice(bytes);
    zip.data.get_mut(to..to + bytes.len())?.copy_from_slice(bytes);
    Some(())
}

/// `page_zip_write_node_ptr`: the record, whose fields have `size` bytes, points to another page.
pub fn page_zip_write_node_ptr(
    zip: &mut page_zip_des_t,
    page: &mut [u8],
    rec: usize,
    size: usize,
    ptr: page_no_t,
    log: &mut mlog_t,
) {
    let field = rec + size - REC_NODE_PTR_SIZE;
    mach_write_to_4(page, field, ptr);
    let to = zip.stored_at(rec_get_heap_no(page, rec, true), REC_NODE_PTR_SIZE);
    write_stored(zip, page, field, to, REC_NODE_PTR_SIZE, MLOG_ZIP_WRITE_NODE_PTR, log);
}

/// `page_zip_write_trx_id_and_roll_ptr`: takes them from the page, where they are written already.
pub fn page_zip_write_trx_id_and_roll_ptr(zip: &mut page_zip_des_t, page: &[u8], rec: usize, trx_id_offset: usize) {
    let to = zip.stored_at(rec_get_heap_no(page, rec, true), TRX_ROLL_LEN);
    let from = rec + trx_id_offset;
    zip.data[to..to + TRX_ROLL_LEN].copy_from_slice(&page[from..from + TRX_ROLL_LEN]);
}

/// `page_zip_rec_set_deleted`
pub fn page_zip_rec_set_deleted(zip: &mut page_zip_des_t, rec: usize, flag: bool) {
    let slot = zip.dir_find(rec);
    set_bit(zip, slot, PAGE_ZIP_DIR_SLOT_DEL, flag);
}

/// `page_zip_rec_set_owned`
pub fn page_zip_rec_set_owned(zip: &mut page_zip_des_t, rec: usize, flag: bool) {
    let slot = zip.dir_find(rec);
    set_bit(zip, slot, PAGE_ZIP_DIR_SLOT_OWNED, flag);
}

/// `page_zip_dir_insert`: the record stands behind `prev_rec` now. `free_rec`: the one whose place it took, as it was on the
/// free list
pub fn page_zip_dir_insert(zip: &mut page_zip_des_t, prev_rec: usize, free_rec: Option<usize>, rec: usize) {
    let size = zip.size();
    let slot_rec = if page_rec_is_infimum(prev_rec) {
        size
    } else {
        // The number of records in the header counts the new one already.
        let start = zip.dir_user() + if free_rec.is_none() { PAGE_ZIP_DIR_SLOT_SIZE } else { 0 };
        zip.dir_find_low(start, size, prev_rec)
            .expect("the record before is in the directory")
    };
    let slot_free = match free_rec {
        Some(free) => {
            zip.dir_find_low(zip.dir_start(), size, free)
                .expect("it is in the directory")
                + PAGE_ZIP_DIR_SLOT_SIZE
        }
        None => size - PAGE_ZIP_DIR_SLOT_SIZE * (zip.n_dense() - 1),
    };
    zip.data
        .copy_within(slot_free..slot_rec, slot_free - PAGE_ZIP_DIR_SLOT_SIZE);
    mach_write_to_2(&mut zip.data, slot_rec - PAGE_ZIP_DIR_SLOT_SIZE, rec);
}

/// `page_zip_dir_delete`: the record goes from the list to the free list, in front of `free`. It counts the records down in both
/// headers, and empties what lies uncompressed.
pub fn page_zip_dir_delete(
    zip: &mut page_zip_des_t,
    page: &mut [u8],
    rec: usize,
    index: &dict_index_t,
    offsets: &Offsets,
    free: usize,
) {
    let slot_rec = zip.dir_find(rec);
    let n_recs = page_get_n_recs(page) - 1;
    page_zip_header_set_field(zip, page, PAGE_N_RECS, n_recs);
    let slot_free = match free {
        0 => zip.dir_start(),
        _ => zip.dir_find_free(free).expect("it is on the free list") + PAGE_ZIP_DIR_SLOT_SIZE,
    };
    if slot_rec > slot_free {
        zip.data
            .copy_within(slot_free..slot_rec, slot_free + PAGE_ZIP_DIR_SLOT_SIZE);
    }
    mach_write_to_2(&mut zip.data, slot_free, rec);
    if page_is_leaf(page) && index.is_clustered() && offsets.any_extern() {
        let n_ext = offsets.n_extern();
        let blob_no = page_zip_get_n_prev_extern(zip, page, rec, index);
        assert!(blob_no + n_ext <= zip.n_blobs);
        let externs = zip.dir_start() - zip.n_dense() * TRX_ROLL_LEN;
        let ext_end = externs - zip.n_blobs * EXTERN;
        zip.n_blobs -= n_ext;
        let moved = (zip.n_blobs - blob_no) * EXTERN;
        zip.data.copy_within(ext_end..ext_end + moved, ext_end + n_ext * EXTERN);
        zip.data[ext_end..ext_end + n_ext * EXTERN].fill(0);
    }
    page[rec - REC_N_NEW_EXTRA_BYTES] = 0;
    page_zip_clear_rec(zip, page, rec, index, offsets);
}

/// `page_zip_clear_rec`: what is not in the stream is zero in a deleted record.
fn page_zip_clear_rec(zip: &mut page_zip_des_t, page: &mut [u8], rec: usize, index: &dict_index_t, offsets: &Offsets) {
    let heap_no = rec_get_heap_no(page, rec, true);
    if !page_is_leaf(page) {
        let end = rec + offsets.data_size();
        page[end - REC_NODE_PTR_SIZE..end].fill(0);
        let at = zip.stored_at(heap_no, REC_NODE_PTR_SIZE);
        zip.data[at..at + REC_NODE_PTR_SIZE].fill(0);
    } else if index.is_clustered() {
        let at = rec + offsets.nth(index, index.trx_id_pos()).0;
        page[at..at + TRX_ROLL_LEN].fill(0);
        let at = zip.stored_at(heap_no, TRX_ROLL_LEN);
        zip.data[at..at + TRX_ROLL_LEN].fill(0);
        for n in (0..offsets.n_fields()).filter(|n| offsets.nth_extern(index, *n)) {
            let (offs, len) = offsets.nth(index, n);
            let end = rec + offs + len as usize;
            page[end - EXTERN..end].fill(0);
        }
    }
}

/// `page_zip_dir_add_slot`: room in the directory for a record that the heap has got, which the header counts already
pub fn page_zip_dir_add_slot(zip: &mut page_zip_des_t, is_clustered: bool) {
    let n_dense = zip.n_dense() - 1;
    let dir = zip.size() - PAGE_ZIP_DIR_SLOT_SIZE * n_dense;
    let stored = if !page_is_leaf(&zip.data) {
        dir - n_dense * REC_NODE_PTR_SIZE
    } else if is_clustered {
        let stored = dir - n_dense * TRX_ROLL_LEN;
        let externs = stored - zip.n_blobs * EXTERN;
        zip.data
            .copy_within(externs..stored, externs - PAGE_ZIP_CLUST_LEAF_SLOT_SIZE);
        stored
    } else {
        dir
    };
    zip.data.copy_within(stored..dir, stored - PAGE_ZIP_DIR_SLOT_SIZE);
}

/// `page_header_set_field` with a compressed page
pub fn page_zip_header_set_field(zip: &mut page_zip_des_t, page: &mut [u8], field: usize, val: usize) {
    page_header_set_field(page, field, val);
    page_header_set_field(&mut zip.data, field, val);
}

/// What the header says of the records, and which of them own a slot of the directory: as the page has it
pub fn page_zip_sync_header(zip: &mut page_zip_des_t, page: &[u8]) {
    let header = PAGE_HEADER..PAGE_HEADER + PAGE_HEADER_PRIV_END;
    zip.data[header.clone()].copy_from_slice(&page[header]);
}

pub fn page_zip_sync_owned(zip: &mut page_zip_des_t, page: &[u8]) {
    for slot in zip.dir_user()..zip.size() {
        if (zip.size() - slot).is_multiple_of(PAGE_ZIP_DIR_SLOT_SIZE) {
            let rec = mach_read_from_2(&zip.data, slot) & PAGE_ZIP_DIR_SLOT_MASK;
            set_bit(
                zip,
                slot,
                PAGE_ZIP_DIR_SLOT_OWNED,
                rec_get_n_owned(page, rec, true) != 0,
            );
        }
    }
}

/// `page_zip_write_header`: takes bytes of the header over from the page, and logs them for both.
pub fn page_zip_write_header(zip: &mut page_zip_des_t, page: &[u8], at: usize, len: usize, log: &mut mlog_t) {
    zip.data[at..at + len].copy_from_slice(&page[at..at + len]);
    if let Some(b) = mlog_open(log, page, MLOG_ZIP_WRITE_HEADER) {
        b.extend_from_slice(&[at as u8, len as u8]);
        b.extend_from_slice(&page[at..at + len]);
    }
}

/// `page_zip_parse_write_header`
pub fn page_zip_parse_write_header(r: &mut Reader<'_>, page: Option<(&mut [u8], &mut page_zip_des_t)>) -> Option<()> {
    let (at, len) = (usize::from(r.u8()?), usize::from(r.u8()?));
    if len == 0 || at + len >= PAGE_DATA {
        return None;
    }
    let bytes = r.bytes(len)?;
    if let Some((page, zip)) = page {
        page[at..at + len].copy_from_slice(bytes);
        zip.data[at..at + len].copy_from_slice(bytes);
    }
    Some(())
}

/// `page_zip_reorganize`: writes the records anew and compresses the page. The caller moves the locks, by the page as it was, which
/// is left in `zip.reorganized`. False if it does not fit; the page is then the new one, and the compressed one the old.
pub fn page_zip_reorganize(zip: &mut page_zip_des_t, page: &mut [u8], index: &dict_index_t, log: &mut mlog_t) -> bool {
    let old = aligned_copy(page);
    page_create_low(page, true, fil_page_get_type(&old));
    let infimum = page_get_infimum_offset(&old);
    let ok = page_copy_rec_list_end_no_locks(page, &old, infimum, index, &mut mlog_t::none());
    assert!(ok, "page {} does not fit itself", page_get_page_id(&old));
    if !index.is_clustered() && page_is_leaf(page) {
        mach_write_to_8(page, PAGE_HEADER + PAGE_MAX_TRX_ID, page_get_max_trx_id(&old));
    }
    let level = page_zip_level.load(Relaxed) as u32;
    if !page_zip_compress(zip, page, index, level, log) {
        return false;
    }
    zip.reorganized.push([old.to_vec(), page.to_vec()]);
    true
}

/// `page_zip_copy_recs`: the page gets all records of another one, and what its header says of them.
pub fn page_zip_copy_recs(
    zip: &mut page_zip_des_t,
    page: &mut [u8],
    src_zip: &page_zip_des_t,
    src: &[u8],
    index: &dict_index_t,
    log: &mut mlog_t,
) {
    let header = PAGE_HEADER..PAGE_HEADER + PAGE_HEADER_PRIV_END;
    let end = src.len() - FIL_PAGE_DATA_END;
    page[header.clone()].copy_from_slice(&src[header.clone()]);
    page[PAGE_DATA..end].copy_from_slice(&src[PAGE_DATA..end]);
    zip.data[header.clone()].copy_from_slice(&src_zip.data[header]);
    zip.data[PAGE_DATA..].copy_from_slice(&src_zip.data[PAGE_DATA..]);
    (zip.m_end, zip.n_blobs, zip.m_nonempty) = (src_zip.m_end, src_zip.n_blobs, src_zip.m_nonempty);
    let is_first = |p: &[u8]| mach_read_from_4(p, FIL_PAGE_PREV) == FIL_NULL;
    if !page_is_leaf(src) && is_first(src) && !is_first(page) {
        let rec = page_rec_get_next(page, PAGE_NEW_INFIMUM);
        if rec != PAGE_NEW_SUPREMUM {
            page[rec - REC_N_NEW_EXTRA_BYTES] &= !REC_INFO_MIN_REC_FLAG;
        }
    }
    page_zip_compress_write_log(zip, page, index, log);
}
