// Copyright (c) 1995, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/fil/fil0fil.cc, storage/innobase/fsp/fsp0file.cc.
//! Tablespaces and their files. A page number is counted through all files of a tablespace; only the system tablespace
//! has more than one. Files are opened when they are first used, and the ones used least recently are closed again when
//! more than `innodb_open_files` are open.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering::*};
use std::time::Instant;

use parking_lot::{Mutex, RwLock};

use crate::buf0buf::buf_zip_decompress;
use crate::buf0checksum::*;
use crate::db0err::*;
use crate::fil0types::*;
use crate::fsp0fsp::*;
use crate::fsp0types::*;
use crate::log0log::*;
use crate::log0recv::*;
use crate::mach0data::*;
use crate::mtr0log::*;
use crate::mtr0mtr::*;
use crate::mtr0types::*;
use crate::os0file::*;
use crate::page0zip::page_zip_des_t;
use crate::srv0srv::*;
use crate::sync0rw::*;
use crate::sync0types::*;
use crate::univ::*;
use crate::ut0mem::*;

/// Where pages come from: a file, or the buffer pool. Calls may be nested.
pub trait PageSource {
    fn with_page<R>(&self, id: page_id_t, f: impl FnOnce(&[u8]) -> R) -> DbResult<R>;
    /// Bytes that a page of the tablespace has in the file
    fn physical_page_size(&self, space: space_id_t) -> usize;
}

/// A tablespace of one file, opened for reading without a buffer pool, as `innochecksum`, `ibd2sdi` and
/// `ALTER TABLE … IMPORT TABLESPACE` do.
pub struct Datafile {
    file: File,
    pub space_id: space_id_t,
    pub flags: u32,
    pub page_size: page_size_t,
    /// Pages in the file
    pub size: page_no_t,
}

impl Datafile {
    /// `Datafile::open_read_only`, `validate_first_page`
    pub fn open_read_only(path: &Path) -> io::Result<Datafile> {
        Self::new(File::open(path)?, path)
    }

    /// Of a file that is open already, with direct I/O or without
    pub fn new(file: File, path: &Path) -> io::Result<Datafile> {
        let mut head = aligned_buf_t::new(UNIV_PAGE_SIZE_MIN);
        file.read_exact_at(&mut head, 0)?;
        let flags = fsp_header_get_flags(&head);
        let bad = |what: &str| io::Error::new(io::ErrorKind::InvalidData, format!("{}: {what}", path.display()));
        if !fsp_flags_is_valid(flags) {
            return Err(bad("invalid tablespace flags"));
        }
        let page_size = page_size_t::from_flags(flags);
        let size = (file.metadata()?.len() / page_size.physical as u64) as page_no_t;
        let space_id = fsp_header_get_space_id(&head);
        if page_get_space_id(&head) != space_id {
            return Err(bad("page 0 has two different tablespace numbers"));
        }
        Ok(Datafile {
            file,
            space_id,
            flags,
            page_size,
            size,
        })
    }

    pub(crate) fn into_file(self) -> File {
        self.file
    }

    /// Reads a page as it is in the file.
    pub fn read_raw(&self, page_no: page_no_t, buf: &mut [u8]) -> io::Result<()> {
        self.file
            .read_exact_at(buf, page_no as u64 * self.page_size.physical as u64)
    }
}

impl PageSource for Datafile {
    fn with_page<R>(&self, id: page_id_t, f: impl FnOnce(&[u8]) -> R) -> DbResult<R> {
        if id.space != self.space_id {
            return Err(dberr_t::DB_TABLESPACE_NOT_FOUND);
        }
        let mut buf = vec![0; self.page_size.physical];
        self.read_raw(id.page_no, &mut buf).map_err(|_| dberr_t::DB_IO_ERROR)?;
        if self.page_size.is_compressed {
            let mut page = vec![0; self.page_size.logical];
            buf_zip_decompress(&mut page_zip_des_t::new(buf.len()), &buf, &mut page, id)?;
            return Ok(f(&page));
        }
        if matches!(
            fil_page_get_type(&buf),
            FIL_PAGE_COMPRESSED | FIL_PAGE_ENCRYPTED | FIL_PAGE_COMPRESSED_AND_ENCRYPTED
        ) {
            return Err(dberr_t::DB_UNSUPPORTED);
        }
        if buf_page_is_corrupted(&buf, srv_checksum_algorithm_t::CRC32) || page_get_page_no(&buf) != id.page_no {
            return Err(dberr_t::DB_CORRUPTION);
        }
        Ok(f(&buf))
    }

    fn physical_page_size(&self, _: space_id_t) -> usize {
        self.page_size.physical
    }
}

/// `UNDO_INITIAL_SIZE_IN_PAGES`
pub fn undo_initial_size_in_pages() -> page_no_t {
    (16 << 20) / srv_page_size() as page_no_t
}

pub const FIL_IBD_FILE_INITIAL_SIZE: page_no_t = 7;
pub const DD_SPACE_CURRENT_SRV_VERSION: u32 = 90704;
pub const DD_SPACE_CURRENT_SPACE_VERSION: u32 = 1;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum fil_type_t {
    /// No redo, no doublewrite, gone at the next start
    FIL_TYPE_TEMPORARY,
    FIL_TYPE_IMPORT,
    FIL_TYPE_TABLESPACE,
}
pub use fil_type_t::*;

pub struct fil_node_t {
    /// Path relative to the data directory, as the redo log and the dictionary have it: `./db/t.ibd`
    name: Mutex<String>,
    /// Pages
    size: AtomicU32,
    /// Pages when the server made or opened the file; 0 for the file of a table that was there at the start
    pub init_size: page_no_t,
    handle: Mutex<Option<Arc<File>>>,
    /// `space_belongs_in_LRU`: may be closed when too many files are open. The lock of the data directory is that of the
    /// system tablespace.
    belongs_in_lru: bool,
    is_temporary: bool,
    /// Writes to the file, and how many of them the last fsync covered
    modification_counter: AtomicU64,
    flush_counter: Mutex<u64>,
    is_being_extended: Mutex<()>,
}

pub struct fil_space_t {
    pub id: space_id_t,
    name: Mutex<String>,
    flags: AtomicU32,
    pub purpose: fil_type_t,
    /// Guards the allocation of pages.
    pub latch: rw_lock_t,
    files: RwLock<Vec<Arc<fil_node_t>>>,
    /// Pages in all files
    size: AtomicU32,
    /// Copies of what page 0 says; valid under the latch.
    pub size_in_header: AtomicU32,
    pub free_limit: AtomicU32,
    pub free_len: AtomicU32,
    /// Extents that running operations will need
    pub n_reserved_extents: AtomicU32,
    pub autoextend_size_in_bytes: AtomicU64,
    /// Pages by which an undo tablespace grows, and when it last did; 0 for others
    pub undo_extend: AtomicU32,
    pub last_extended: Mutex<Option<Instant>>,
    /// The tablespace is being dropped: nothing new may be read or written.
    pub stop_new_ops: AtomicBool,
}

impl fil_node_t {
    pub fn name(&self) -> String {
        self.name.lock().clone()
    }

    pub fn size(&self) -> page_no_t {
        self.size.load(Relaxed)
    }
}

impl fil_space_t {
    pub fn files(&self) -> Vec<Arc<fil_node_t>> {
        self.files.read().clone()
    }

    pub fn name(&self) -> String {
        self.name.lock().clone()
    }

    #[inline]
    pub fn flags(&self) -> u32 {
        self.flags.load(Relaxed)
    }

    pub fn set_flags(&self, flags: u32) {
        self.flags.store(flags, Relaxed);
    }

    #[inline]
    pub fn size(&self) -> page_no_t {
        self.size.load(Acquire)
    }

    pub fn page_size(&self) -> page_size_t {
        page_size_t::from_flags(self.flags())
    }

    /// Bytes of a page in the file, if the tablespace has compressed tables, else 0
    pub fn zip_size(&self) -> usize {
        match FSP_FLAGS_GET_ZIP_SSIZE(self.flags()) {
            0 => 0,
            ssize => 512 << ssize,
        }
    }

    /// Path of the first file
    pub fn path(&self) -> String {
        self.files.read()[0].name.lock().clone()
    }

    pub fn is_temporary(&self) -> bool {
        self.purpose == FIL_TYPE_TEMPORARY
    }

    fn node(&self, mut page_no: page_no_t) -> Option<(Arc<fil_node_t>, page_no_t)> {
        for n in self.files.read().iter() {
            let size = n.size.load(Relaxed);
            if page_no < size {
                return Some((n.clone(), page_no));
            }
            page_no -= size;
        }
        None
    }
}

pub struct fil_system_t {
    /// `datadir`
    root: PathBuf,
    spaces: RwLock<HashMap<space_id_t, Arc<fil_space_t>>>,
    /// Tablespaces with writes that no fsync has covered yet
    unflushed: Mutex<HashSet<space_id_t>>,
    open: Mutex<VecDeque<Arc<fil_node_t>>>,
    max_n_open: AtomicUsize,
    /// Tablespace files found at startup; recovery opens them by number.
    scanned: Mutex<HashMap<space_id_t, String>>,
}

static fil_system_global: Global<fil_system_t> = Global::new();

#[inline]
pub fn fil_system() -> &'static fil_system_t {
    fil_system_global.get()
}

pub fn fil_init(root: &Path, max_n_open: usize) {
    fil_system_global.set(fil_system_t {
        root: root.to_owned(),
        spaces: Default::default(),
        unflushed: Default::default(),
        open: Default::default(),
        max_n_open: AtomicUsize::new(max_n_open.max(10)),
        scanned: Default::default(),
    });
}

/// `fil_close`
pub fn fil_close_all_files() {
    let s = fil_system();
    fil_flush_file_spaces();
    s.spaces.write().clear();
    s.open.lock().clear();
    fil_system_global.clear();
}

impl fil_system_t {
    pub fn path(&self, name: &str) -> PathBuf {
        self.root.join(name.strip_prefix("./").unwrap_or(name))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// `prepare_file_for_io`
    fn file(&self, node: &Arc<fil_node_t>) -> DbResult<Arc<File>> {
        let mut h = node.handle.lock();
        if let Some(f) = &*h {
            return Ok(f.clone());
        }
        let path = self.path(&node.name.lock());
        let read_only = srv_read_only_mode() && !node.is_temporary;
        let f = Arc::new(os_file_create(&path, false, OS_DATA_FILE, read_only).map_err(|e| os_file_error(&e))?);
        *h = Some(f.clone());
        drop(h);
        if !node.belongs_in_lru {
            return Ok(f);
        }
        let mut open = self.open.lock();
        open.push_back(node.clone());
        let mut left = open.len();
        while open.len() > self.max_n_open.load(Relaxed) && left > 0 {
            left -= 1;
            let Some(old) = open.pop_front() else { break };
            // Who syncs a file holds its counter and comes here for the file.
            let synced = old
                .flush_counter
                .try_lock()
                .is_some_and(|c| *c == old.modification_counter.load(Acquire));
            if !synced || Arc::ptr_eq(&old, node) {
                open.push_back(old);
            } else if let Some(mut h) = old.handle.try_lock() {
                *h = None;
            } else {
                open.push_back(old);
            }
        }
        Ok(f)
    }

    /// `Fil_system::scan`: the tablespace files below the data directory and `others`, which may be missing. Files of undo logs
    /// without an ending lie in `undo_dir` only.
    pub fn scan(&self, others: &[PathBuf], undo_dir: &Path) -> io::Result<usize> {
        let mut found = HashMap::new();
        let root = self.root.canonicalize()?;
        let undo_dir = self.root.join(undo_dir).canonicalize().ok();
        let is_outside = |dir: &&PathBuf| dir.canonicalize().is_ok_and(|dir| !dir.starts_with(&root));
        let mut dirs: Vec<PathBuf> = others.iter().filter(is_outside).cloned().collect();
        dirs.push(self.root.clone());
        while let Some(dir) = dirs.pop() {
            for e in std::fs::read_dir(&dir)?.flatten() {
                let (path, name) = (e.path(), e.file_name().to_string_lossy().into_owned());
                if e.file_type()?.is_dir() {
                    if !name.starts_with('#') {
                        dirs.push(path);
                    }
                    continue;
                }
                let has_undo_logs = || name.starts_with("undo_") && dir.canonicalize().ok() == undo_dir;
                if !(name.ends_with(".ibd") || name.ends_with(".ibu") || has_undo_logs()) {
                    continue;
                }
                let mut head = vec![0; UNIV_PAGE_SIZE_MIN];
                if File::open(&path)?.read_exact_at(&mut head, 0).is_err() {
                    continue;
                }
                let id = page_get_space_id(&head);
                if id == 0 || id != fsp_header_get_space_id(&head) {
                    continue;
                }
                let name = match path.strip_prefix(&self.root) {
                    Ok(path) => format!("./{}", path.display()),
                    Err(_) => path.display().to_string(),
                };
                found.insert(id, name);
            }
        }
        let n = found.len();
        *self.scanned.lock() = found;
        Ok(n)
    }

    pub fn get_scanned_filename_by_space_id(&self, id: space_id_t) -> Option<String> {
        self.scanned.lock().get(&id).cloned()
    }

    pub fn scanned_ids(&self) -> Vec<space_id_t> {
        let mut v: Vec<_> = self.scanned.lock().keys().copied().collect();
        v.sort_unstable();
        v
    }

    pub fn erase_path(&self, id: space_id_t) {
        self.scanned.lock().remove(&id);
    }
}

#[inline]
pub fn fil_space_get(id: space_id_t) -> Option<Arc<fil_space_t>> {
    fil_system().spaces.read().get(&id).cloned()
}

/// `fil_space_get`, where a missing tablespace is an error of the caller's table
pub fn fil_space_acquire(id: space_id_t) -> DbResult<Arc<fil_space_t>> {
    match fil_space_get(id) {
        Some(s) if !s.stop_new_ops.load(Acquire) => Ok(s),
        Some(_) => Err(dberr_t::DB_TABLESPACE_DELETED),
        None => Err(dberr_t::DB_TABLESPACE_NOT_FOUND),
    }
}

pub fn fil_space_ids() -> Vec<space_id_t> {
    fil_system().spaces.read().keys().copied().collect()
}

/// `fil_space_create`. `None` if the number is taken.
pub fn fil_space_create(name: &str, id: space_id_t, flags: u32, purpose: fil_type_t) -> Option<Arc<fil_space_t>> {
    let space = Arc::new(fil_space_t {
        id,
        name: Mutex::new(name.to_owned()),
        flags: AtomicU32::new(flags),
        purpose,
        latch: rw_lock_t::new(SYNC_FSP),
        files: Default::default(),
        size: AtomicU32::new(0),
        size_in_header: AtomicU32::new(0),
        free_limit: AtomicU32::new(0),
        free_len: AtomicU32::new(0),
        n_reserved_extents: AtomicU32::new(0),
        autoextend_size_in_bytes: AtomicU64::new(0),
        undo_extend: AtomicU32::new(if fsp_is_undo_tablespace(id) && id != TRX_SYS_SPACE {
            undo_initial_size_in_pages()
        } else {
            0
        }),
        last_extended: Mutex::new(None),
        stop_new_ops: AtomicBool::new(false),
    });
    let mut m = fil_system().spaces.write();
    if m.contains_key(&id) {
        return None;
    }
    m.insert(id, space.clone());
    Some(space)
}

/// `fil_node_create`
pub fn fil_node_create(space: &fil_space_t, name: &str, size: page_no_t) {
    fil_node_create_open(space, name, size, size, None);
}

/// `fil_node_create` with the file, if it is open already
pub(crate) fn fil_node_create_open(
    space: &fil_space_t,
    name: &str,
    size: page_no_t,
    init_size: page_no_t,
    file: Option<File>,
) {
    space.files.write().push(Arc::new(fil_node_t {
        name: Mutex::new(name.to_owned()),
        size: AtomicU32::new(size),
        init_size,
        handle: Mutex::new(file.map(Arc::new)),
        belongs_in_lru: !fsp_is_undo_tablespace(space.id),
        is_temporary: space.is_temporary(),
        modification_counter: AtomicU64::new(0),
        flush_counter: Mutex::new(0),
        is_being_extended: Mutex::new(()),
    }));
    space.size.fetch_add(size, AcqRel);
}

/// `fil_io` of one page, reading
pub fn fil_io_read(id: page_id_t, buf: &mut [u8]) -> DbResult<()> {
    let space = fil_space_get(id.space).ok_or(dberr_t::DB_TABLESPACE_DELETED)?;
    let (node, n) = space.node(id.page_no).ok_or(dberr_t::DB_ERROR)?;
    os_file_read(&*fil_system().file(&node)?, buf, n as u64 * buf.len() as u64)
}

/// `fil_io` of one page, writing. Who writes sees to the fsync: [`fil_flush`].
pub fn fil_io_write(id: page_id_t, buf: &[u8]) -> DbResult<()> {
    let space = fil_space_get(id.space).ok_or(dberr_t::DB_TABLESPACE_DELETED)?;
    let (node, n) = space.node(id.page_no).ok_or(dberr_t::DB_ERROR)?;
    let file = fil_system().file(&node)?;
    os_file_write(&file, buf, n as u64 * buf.len() as u64)?;
    // After the write: an fsync covers what is counted when it begins.
    node.modification_counter.fetch_add(1, AcqRel);
    if !space.is_temporary() {
        fil_system().unflushed.lock().insert(space.id);
    }
    Ok(())
}

/// Brings the writes to the tablespace so far to the disk.
pub fn fil_flush(id: space_id_t) {
    use srv_unix_flush_t::*;
    let unflushed = &fil_system().unflushed;
    let space = fil_space_get(id);
    let Some(space) = space.filter(|_| !matches!(srv_unix_file_flush_method(), NOSYNC | O_DIRECT_NO_FSYNC)) else {
        unflushed.lock().remove(&id);
        return;
    };
    let files = space.files.read().clone();
    for node in &files {
        let want = node.modification_counter.load(Acquire);
        // Who comes while another thread syncs waits for it, and may find its own writes covered.
        let mut done = node.flush_counter.lock();
        if *done >= want {
            continue;
        }
        let upto = node.modification_counter.load(Acquire);
        if let Ok(f) = fil_system().file(node) {
            os_file_flush(&f);
        }
        *done = upto;
    }
    // Who looks for unflushed files must not miss one whose fsync has not ended.
    let mut unflushed = unflushed.lock();
    if files
        .iter()
        .all(|n| *n.flush_counter.lock() == n.modification_counter.load(Acquire))
    {
        unflushed.remove(&id);
    }
}

pub fn fil_flush_file_spaces() {
    let ids: Vec<_> = fil_system().unflushed.lock().iter().copied().collect();
    ids.into_iter().for_each(fil_flush);
}

/// `fil_op_write_log`
fn fil_op_write_log(typ: u8, space_id: space_id_t, path: &str, new_path: Option<&str>, flags: u32) -> lsn_t {
    let mut mtr = mtr_t::start();
    mlog_write_initial_log_record_low(&mut mtr.log, typ, space_id, 0);
    let log = &mut mtr.log.buf;
    if typ == MLOG_FILE_CREATE {
        log.extend_from_slice(&flags.to_be_bytes());
    }
    for p in std::iter::once(path).chain(new_path) {
        log.extend_from_slice(&(p.len() as u16 + 1).to_be_bytes());
        log.extend_from_slice(p.as_bytes());
        log.push(0);
    }
    mtr.commit();
    mtr.commit_lsn()
}

/// `fil_write_initial_pages`: page 0 of a new file; the other pages are zeros.
fn fil_write_initial_pages(file: &File, size: page_no_t, space_id: space_id_t, flags: u32) -> DbResult<()> {
    let page_size = page_size_t::from_flags(flags);
    os_file_set_size(file, 0, size as u64 * page_size.physical as u64)?;
    let mut page = aligned_buf_t::new(page_size.physical);
    fsp_header_init_fields(&mut page, space_id, flags);
    mach_write_to_4(&mut page, FIL_PAGE_SPACE_ID, space_id);
    mach_write_to_4(&mut page, FIL_PAGE_SRV_VERSION, DD_SPACE_CURRENT_SRV_VERSION);
    mach_write_to_4(&mut page, FIL_PAGE_SPACE_VERSION, DD_SPACE_CURRENT_SPACE_VERSION);
    if page_size.is_compressed {
        buf_flush_init_zip_for_writing(&mut page, 0);
    } else {
        buf_flush_init_for_writing(&mut page, 0, srv_checksum_algorithm_t::CRC32, false);
    }
    os_file_write(file, &page, 0)?;
    os_file_flush(file);
    Ok(())
}

/// `fil_ibd_create`, `fil_ibt_create`: a new tablespace with its file. The caller makes the header with
/// `fsp_header_init()`.
pub fn fil_create_tablespace(
    space_id: space_id_t,
    name: &str,
    path: &str,
    flags: u32,
    size: page_no_t,
    typ: fil_type_t,
) -> DbResult<Arc<fil_space_t>> {
    if flags & FSP_FLAGS_MASK_ENCRYPTION != 0 {
        return Err(dberr_t::DB_UNSUPPORTED);
    }
    let full = fil_system().path(path);
    if let Some(d) = full.parent() {
        std::fs::create_dir_all(d).map_err(|e| os_file_error(&e))?;
    }
    let file = os_file_create(&full, true, OS_DATA_FILE, false).map_err(|e| os_file_error(&e))?;
    let made = fil_write_initial_pages(&file, size, space_id, flags)
        .and_then(|()| fil_space_create(name, space_id, flags, typ).ok_or(dberr_t::DB_TABLESPACE_EXISTS));
    let space = match made {
        Ok(s) => s,
        Err(e) => {
            let _ = std::fs::remove_file(&full);
            return Err(e);
        }
    };
    os_dir_flush(&full);
    fil_node_create(&space, path, size);
    if typ != FIL_TYPE_TEMPORARY {
        fil_op_write_log(MLOG_FILE_CREATE, space_id, path, None, flags);
    }
    Ok(space)
}

/// `fil_set_autoextend_size`
pub fn fil_set_autoextend_size(space_id: space_id_t, autoextend_size: u64) {
    if let Some(space) = fil_space_get(space_id) {
        space.autoextend_size_in_bytes.store(autoextend_size, Relaxed);
    }
}

/// `fil_ibd_open`: makes a tablespace known whose file is there.
pub fn fil_ibd_open(space_id: space_id_t, name: &str, path: &str) -> DbResult<Arc<fil_space_t>> {
    if let Some(s) = fil_space_get(space_id) {
        return Ok(s);
    }
    let full = fil_system().path(path);
    let file = Datafile::open_read_only(&full).map_err(|e| match e.kind() {
        io::ErrorKind::InvalidData => dberr_t::DB_CORRUPTION,
        _ => os_file_error(&e),
    })?;
    if file.space_id != space_id {
        return Err(dberr_t::DB_TABLESPACE_NOT_FOUND);
    }
    if file.flags & FSP_FLAGS_MASK_ENCRYPTION != 0 {
        return Err(dberr_t::DB_UNSUPPORTED);
    }
    if file.page_size.logical != srv_page_size() {
        return Err(dberr_t::DB_ERROR);
    }
    let (flags, size) = (file.flags, file.size);
    // To close it later would give back the lock that comes with the handle for writing.
    drop(file);
    let Some(space) = fil_space_create(name, space_id, flags, FIL_TYPE_TABLESPACE) else {
        return fil_space_get(space_id).ok_or(dberr_t::DB_ERROR);
    };
    // As in MySQL, which measures only those of undo logs.
    let init_size = if fsp_is_undo_tablespace(space_id) { size } else { 0 };
    fil_node_create_open(&space, path, size, init_size, None);
    fil_space_read_header(&space)?;
    Ok(space)
}

/// The copies of the header's numbers that the allocation of pages works with
pub fn fil_space_read_header(space: &fil_space_t) -> DbResult<()> {
    let mut page = aligned_buf_t::new(space.page_size().physical);
    fil_io_read(page_id_t::new(space.id, 0), &mut page)?;
    space
        .size_in_header
        .store(fsp_header_get_field(&page, FSP_SIZE), Relaxed);
    space
        .free_limit
        .store(fsp_header_get_field(&page, FSP_FREE_LIMIT), Relaxed);
    space.free_len.store(
        crate::fut0lst::flst_get_len(&page, FSP_HEADER_OFFSET + FSP_FREE),
        Relaxed,
    );
    Ok(())
}

/// `fil_tablespace_open_for_recovery`: by the number, from what the scan found
pub fn fil_tablespace_open_for_recovery(space_id: space_id_t) -> DbResult<Arc<fil_space_t>> {
    if let Some(s) = fil_space_get(space_id) {
        return Ok(s);
    }
    let path = fil_system()
        .get_scanned_filename_by_space_id(space_id)
        .ok_or(dberr_t::DB_TABLESPACE_NOT_FOUND)?;
    fil_ibd_open(space_id, &fil_path_to_space_name(&path), &path)
}

/// `Fil_path::make_space_name`-like: `./db/t.ibd` is `db/t`
pub fn fil_path_to_space_name(path: &str) -> String {
    let p = path.strip_prefix("./").unwrap_or(path);
    p.strip_suffix(".ibd").unwrap_or(p).to_owned()
}

/// Forgets the tablespace. Its pages must be out of the buffer pool.
pub fn fil_space_free(space_id: space_id_t) -> Option<Arc<fil_space_t>> {
    let s = fil_system();
    let space = s.spaces.write().remove(&space_id)?;
    s.unflushed.lock().remove(&space_id);
    let files = space.files.read();
    s.open.lock().retain(|n| !files.iter().any(|f| Arc::ptr_eq(f, n)));
    drop(files);
    Some(space)
}

/// `fil_delete_tablespace`
pub fn fil_delete_tablespace(space_id: space_id_t) -> DbResult<()> {
    let space = fil_space_get(space_id).ok_or(dberr_t::DB_TABLESPACE_NOT_FOUND)?;
    space.stop_new_ops.store(true, Release);
    crate::buf0buf::buf_pool().LRU_remove_pages(space_id);
    let path = space.path();
    if space.purpose != FIL_TYPE_TEMPORARY {
        // The file must not go before the log says so.
        log_write_up_to(fil_op_write_log(MLOG_FILE_DELETE, space_id, &path, None, 0));
    }
    fil_space_free(space_id);
    // Or purge would look for the file that the start found.
    fil_system().erase_path(space_id);
    let full = fil_system().path(&path);
    std::fs::remove_file(&full).map_err(|e| os_file_error(&e))?;
    os_dir_flush(&full);
    Ok(())
}

/// `fil_rename_tablespace`
pub fn fil_rename_tablespace(space_id: space_id_t, new_name: &str, new_path: &str) -> DbResult<()> {
    let space = fil_space_acquire(space_id)?;
    let (from, to) = (space.path(), fil_system().path(new_path));
    if to.exists() {
        return Err(dberr_t::DB_TABLESPACE_EXISTS);
    }
    if let Some(d) = to.parent() {
        std::fs::create_dir_all(d).map_err(|e| os_file_error(&e))?;
    }
    if !space.is_temporary() {
        log_write_up_to(fil_op_write_log(MLOG_FILE_RENAME, space_id, &from, Some(new_path), 0));
    }
    // An open handle stays good through a rename.
    let files = space.files.read();
    let mut name = files[0].name.lock();
    std::fs::rename(fil_system().path(&from), &to).map_err(|e| os_file_error(&e))?;
    os_dir_flush(&to);
    if let Some(found) = fil_system().scanned.lock().get_mut(&space_id) {
        *found = new_path.to_owned();
    }
    *name = new_path.to_owned();
    *space.name.lock() = new_name.to_owned();
    Ok(())
}

/// `fil_rename_tablespace_by_id`: the name only, for a tablespace that is not named after its file
pub fn fil_rename_tablespace_by_id(space_id: space_id_t, new_name: &str) {
    if let Some(space) = fil_space_get(space_id) {
        *space.name.lock() = new_name.to_owned();
    }
}

/// `fil_space_extend`: until the tablespace has `size` pages. False if the disk is full.
pub fn fil_space_extend(space: &fil_space_t, size: page_no_t) -> bool {
    let node = space.files.read().last().expect("a tablespace has a file").clone();
    let _g = node.is_being_extended.lock();
    if size <= space.size() {
        return true;
    }
    let phy = space.page_size().physical as u64;
    let Ok(file) = fil_system().file(&node) else {
        return false;
    };
    let Ok(start) = file.metadata().map(|m| m.len()) else {
        return false;
    };
    let node_size = node.size.load(Relaxed) + (size - space.size());
    let want = node_size as u64 * phy;
    if want > start {
        if !recv_recovery_is_on() && !space.is_temporary() {
            let mut mtr = mtr_t::start();
            mlog_write_initial_log_record_low(&mut mtr.log, MLOG_FILE_EXTEND, space.id, 0);
            mtr.log.buf.extend_from_slice(&start.to_be_bytes());
            mtr.log.buf.extend_from_slice(&(want - start).to_be_bytes());
            mtr.commit();
        }
        if os_file_set_size(&file, start, want - start).is_err() {
            return false;
        }
        node.modification_counter.fetch_add(1, AcqRel);
        if !space.is_temporary() {
            os_file_flush(&file);
        }
    }
    node.size.store(node_size, Release);
    space.size.store(size, Release);
    true
}

/// Makes the tablespace as large as its last file is: recovery extends files before it reads their pages.
pub fn fil_space_extend_file(space: &fil_space_t, offset: u64, len: u64) -> DbResult<()> {
    let node = space.files.read().last().expect("a tablespace has a file").clone();
    let phy = space.page_size().physical as u64;
    let file = fil_system().file(&node)?;
    let now = file.metadata().map_err(|e| os_file_error(&e))?.len();
    if offset + len > now {
        os_file_set_size(&file, now, offset + len - now)?;
        os_file_flush(&file);
    }
    let pages = (now.max(offset + len) / phy) as page_no_t;
    let old = node.size.swap(pages, AcqRel);
    space.size.fetch_add(pages.wrapping_sub(old), AcqRel);
    Ok(())
}

/// `fil_space_reserve_free_extents`
pub fn fil_space_reserve_free_extents(space: &fil_space_t, n_free_now: u32, n_to_reserve: u32) -> bool {
    space
        .n_reserved_extents
        .try_update(AcqRel, Acquire, |n| {
            (n + n_to_reserve <= n_free_now).then_some(n + n_to_reserve)
        })
        .is_ok()
}

pub fn fil_space_release_free_extents(space: &fil_space_t, n: u32) {
    space.n_reserved_extents.fetch_sub(n, AcqRel);
}

/// `fil_write_flushed_lsn`: marks the system tablespace as closed cleanly at `lsn`.
pub fn fil_write_flushed_lsn(lsn: lsn_t) -> DbResult<()> {
    let id = page_id_t::new(TRX_SYS_SPACE, 0);
    let mut page = aligned_buf_t::new(srv_page_size());
    fil_io_read(id, &mut page)?;
    mach_write_to_8(&mut page, FIL_PAGE_FILE_FLUSH_LSN, lsn);
    // The checksum does not cover the field.
    fil_io_write(id, &page)?;
    fil_flush(TRX_SYS_SPACE);
    Ok(())
}
