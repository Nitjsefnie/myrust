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
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering::*};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use parking_lot::{Mutex, RwLock};

use crate::buf0checksum::*;
use crate::db0err::*;
use crate::fil0path::*;
use crate::fil0types::*;
use crate::fsp0fsp::*;
use crate::fsp0sysspace::sys_growth_t;
use crate::fsp0types::*;
use crate::ib_log;
use crate::log0log::*;
use crate::log0recv::*;
use crate::mach0data::*;
use crate::mtr0log::*;
use crate::mtr0mtr::*;
use crate::mtr0types::*;
use crate::os0file::*;
use crate::sync0rw::*;
use crate::sync0types::*;
use crate::univ::*;
use crate::ut0mem::*;
use errors::*;

/// Where pages come from: a file, or the buffer pool. Calls may be nested.
pub trait PageSource {
    fn with_page<R>(&self, id: page_id_t, f: impl FnOnce(&[u8]) -> R) -> DbResult<R>;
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
        let file = File::open(path)?;
        let mut head = [0; UNIV_PAGE_SIZE_MIN];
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
        if self.page_size.is_compressed {
            return Err(dberr_t::DB_UNSUPPORTED);
        }
        let mut buf = vec![0; self.page_size.physical];
        self.read_raw(id.page_no, &mut buf).map_err(|_| dberr_t::DB_IO_ERROR)?;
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
    /// Pages, and how many there were when the server began with the file
    size: AtomicU32,
    init_size: page_no_t,
    handle: Mutex<Option<Arc<File>>>,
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
    /// How the system tablespace and the temporary one grow, which have more than one file
    pub growth: OnceLock<sys_growth_t>,
    /// `m_is_tablespace_full`: the log has it.
    pub is_full: AtomicBool,
    /// The tablespace is being dropped: nothing new may be read or written.
    pub stop_new_ops: AtomicBool,
}

impl fil_space_t {
    pub fn name(&self) -> String {
        self.name.lock().clone()
    }

    /// `fil_rename_tablespace_by_id`: the name alone, for a tablespace of many tables
    pub fn set_name(&self, name: &str) {
        name.clone_into(&mut self.name.lock());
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

    pub fn init_size(&self) -> page_no_t {
        self.files.read()[0].init_size
    }

    /// Pages of the file that grows
    pub fn last_file_size(&self) -> page_no_t {
        self.files.read().last().map_or(0, |f| f.size.load(Relaxed))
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
    dirs: OnceLock<scan_dirs_t>,
    /// Tablespace files found at startup; recovery opens them by number.
    scanned: Mutex<HashMap<space_id_t, String>>,
}

/// `Tablespace_dirs`
struct scan_dirs_t {
    dirs: Vec<String>,
    /// `innodb_undo_directory`, and whether nothing else is looked for there
    undo: String,
    undo_is_unique: bool,
}

fn is_same_or_ancestor(dir: &str, other: &str) -> bool {
    fil_path_is_same_as(dir, other) || fil_path_is_ancestor(dir, other)
}

/// `Tablespace_dirs::add_path`: one below another is looked through with that one.
fn add_scan_dir(dirs: &mut Vec<String>, path: &str, is_undo_dir: bool) {
    let ignore = |path: &str, reason: &str| ib_log!(Warning, ER_IB_MSG_IGNORE_SCAN_PATH, path, reason);
    if path.is_empty() {
        return;
    }
    if path == "/" {
        return ignore(path, "the root directory '/' is not allowed to be scanned.");
    }
    if path.contains('*') {
        return ignore(path, "it contains '*'.");
    }
    let path_with_end = format!("{}/", path.trim_end_matches('/'));
    let real = |path: &str| format!("{}/", get_real_path(path).to_string_lossy());
    if let Some(above) = dirs.iter().find(|dir| is_same_or_ancestor(dir, path)) {
        if !is_undo_dir && !fil_path_is_same_as(above, path) {
            let reason = format!("it is a sub-directory of '{}", real(above));
            ignore(path, &reason);
        }
        return;
    }
    dirs.retain(|dir| {
        let is_below = fil_path_is_ancestor(path, dir);
        if is_below {
            let reason = format!("it is a sub-directory of '{path_with_end}");
            ignore(dir, &reason);
        }
        !is_below
    });
    dirs.push(path_with_end);
}

/// `Fil_path::is_undo_tablespace_name`: `undo_001`, `undo001` and every `.ibu`
fn is_undo_tablespace_name(name: &str) -> bool {
    let number = name.strip_prefix("undo").map(|n| n.strip_prefix('_').unwrap_or(n));
    number.is_some_and(|n| n.len() == 3 && n.bytes().all(|b| b.is_ascii_digit()))
        || (name.ends_with(".ibu") && name.len() > 4)
}

/// `Fil_system::get_tablespace_id`: `None` if the file is none that a tablespace can have
fn get_tablespace_id(path: &Path) -> Option<space_id_t> {
    let mut head = vec![0; UNIV_PAGE_SIZE_MIN];
    File::open(path).and_then(|f| f.read_exact_at(&mut head, 0)).ok()?;
    let id = page_get_space_id(&head);
    (id != 0 && id == fsp_header_get_space_id(&head)).then_some(id)
}

pub(crate) static fil_system_global: Global<fil_system_t> = Global::new();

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
        dirs: OnceLock::new(),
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

    /// `fil_set_scan_dirs`: where tablespaces are looked for, after the data directory, and where undo tablespaces are made
    pub fn set_dirs(&self, directories: &[String], undo: &str) {
        let mut dirs = vec!["./".to_owned()];
        for dir in directories {
            add_scan_dir(&mut dirs, dir, false);
        }
        let undo_is_unique = !dirs.iter().any(|dir| is_same_or_ancestor(dir, undo));
        if undo_is_unique {
            add_scan_dir(&mut dirs, undo, true);
        }
        let text = format!("Directories to scan '{}'", dirs.join(";"));
        ib_log!(Information, ER_IB_MSG_378, &text);
        let undo = undo.to_owned();
        let _ = self.dirs.set(scan_dirs_t {
            dirs,
            undo,
            undo_is_unique,
        });
    }

    /// `MySQL_undo_path`
    pub fn undo_dir(&self) -> &str {
        self.dirs.get().map_or("./", |d| &d.undo)
    }

    /// The directory of undo tablespaces, if it is for nothing else (`MySQL_undo_path_is_unique`)
    pub fn undo_dir_if_unique(&self) -> Option<&str> {
        self.dirs.get().filter(|d| d.undo_is_unique).map(|d| d.undo.as_str())
    }

    /// The directories where tablespaces are looked for
    pub fn scan_dirs(&self) -> Vec<&str> {
        let dirs = self.dirs.get().map(|d| d.dirs.iter().map(String::as_str).collect());
        dirs.unwrap_or_else(|| vec!["./"])
    }

    /// `prepare_file_for_io`
    fn file(&self, node: &Arc<fil_node_t>) -> DbResult<Arc<File>> {
        let mut h = node.handle.lock();
        if let Some(f) = &*h {
            return Ok(f.clone());
        }
        let path = self.path(&node.name.lock());
        let f = Arc::new(os_file_create(&path, false, OS_DATA_FILE, false).map_err(|e| os_file_error(&e))?);
        *h = Some(f.clone());
        drop(h);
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

    /// `Tablespace_dirs::scan`: the tablespace files below the directories. Two with the same number end the start.
    pub fn scan(&self) -> DbResult<()> {
        let mut found: HashMap<space_id_t, Vec<String>> = HashMap::new();
        let mut n_checked = 0;
        for root in self.scan_dirs() {
            ib_log!(Information, ER_IB_MSG_379, &format!("Scanning '{root}'"));
            let mut dirs = vec![root.to_owned()];
            while let Some(dir) = dirs.pop() {
                let Ok(entries) = std::fs::read_dir(self.path(&dir)) else {
                    ib_log!(Information, ER_IB_MSG_784, &format!("Failed to walk directory '{dir}'"));
                    continue;
                };
                for e in entries.flatten() {
                    let name = e.file_name().to_string_lossy().into_owned();
                    let path = format!("{}/{name}", dir.trim_end_matches('/'));
                    if e.path().is_dir() {
                        if !name.starts_with('.') {
                            dirs.push(path);
                        }
                    } else if (name.ends_with(".ibd") && name.len() > 4) || is_undo_tablespace_name(&name) {
                        n_checked += 1;
                        if let Some(id) = get_tablespace_id(&e.path()) {
                            found.entry(id).or_default().push(path);
                        } else {
                            let text = format!("Ignoring '{path}' invalid tablespace ID in the header");
                            ib_log!(Information, ER_IB_MSG_374, &text);
                        }
                    }
                }
            }
        }
        let text = format!("Completed space ID check of {n_checked} files.");
        ib_log!(Information, ER_IB_MSG_383, &text);
        let mut duplicates: Vec<_> = found.iter_mut().filter(|(_, paths)| paths.len() > 1).collect();
        if !duplicates.is_empty() {
            let text = "Multiple files found for the same tablespace ID:";
            ib_log!(Error, ER_IB_MSG_384, text);
            duplicates.sort_unstable_by_key(|(id, _)| **id);
            for (id, paths) in duplicates {
                paths.sort_unstable();
                let text = format!("Tablespace ID: {id} = ['{}']\n", paths.join("', '"));
                ib_log!(Error, ER_IB_MSG_377, &text);
            }
            return Err(dberr_t::DB_FAIL);
        }
        let first = |(id, mut paths): (space_id_t, Vec<String>)| Some((id, paths.pop()?));
        *self.scanned.lock() = found.into_iter().filter_map(first).collect();
        Ok(())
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

/// `fil_space_get_by_name`
pub fn fil_space_get_by_name(name: &str) -> Option<Arc<fil_space_t>> {
    fil_system()
        .spaces
        .read()
        .values()
        .find(|s| *s.name.lock() == name)
        .cloned()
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
        growth: OnceLock::new(),
        is_full: AtomicBool::new(false),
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
    space.files.write().push(Arc::new(fil_node_t {
        name: Mutex::new(name.to_owned()),
        size: AtomicU32::new(size),
        init_size: size,
        handle: Mutex::new(None),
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
    let Some(space) = fil_space_create(name, space_id, file.flags, FIL_TYPE_TABLESPACE) else {
        return fil_space_get(space_id).ok_or(dberr_t::DB_ERROR);
    };
    fil_node_create(&space, path, file.size);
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
