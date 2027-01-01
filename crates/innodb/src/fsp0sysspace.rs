// Copyright (c) 2013, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/fsp/fsp0sysspace.cc, storage/innobase/fsp/fsp0space.cc.
//! The system tablespace and the shared temporary one: files of given sizes, of which the last one may grow.

use std::os::unix::fs::FileTypeExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};

use crate::db0err::*;
use crate::fil0fil::*;
use crate::fil0path::fil_path_make;
use crate::fsp0fsp::fsp_extent_size;
use crate::ib_log;
use crate::os0file::*;
use crate::univ::*;
use errors::*;

/// `innodb_autoextend_increment`, in MiB
pub static sys_tablespace_auto_extend_increment: AtomicU32 = AtomicU32::new(64);

/// `Datafile`, of a system tablespace
#[derive(Clone, Debug)]
pub struct sys_datafile_t {
    /// As `innodb_data_file_path` has it
    pub name: String,
    pub path: String,
    /// In pages
    pub size: page_no_t,
    exists: bool,
}

impl sys_datafile_t {
    /// `m_filename`
    fn filename(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or(&self.path)
    }
}

#[derive(Clone, Debug)]
pub struct SysTablespace {
    pub name: &'static str,
    space_id: space_id_t,
    pub files: Vec<sys_datafile_t>,
    auto_extend_last_file: bool,
    /// In pages; 0 is no limit.
    last_file_size_max: page_no_t,
}

/// How the last file of a system tablespace grows
#[derive(Clone, Copy, Debug)]
pub struct sys_growth_t {
    pub auto_extend: bool,
    pub last_file_size_max: page_no_t,
}

/// Pages in a mebibyte
fn pages_per_mib() -> page_no_t {
    ((1 << 20) / srv_page_size()) as page_no_t
}

/// `parse_units`: a size in pages, whole mebibytes
fn parse_units(rest: &mut &str) -> page_no_t {
    let text = rest.trim_start();
    let digits = text.find(|c: char| !c.is_ascii_digit()).unwrap_or(text.len());
    let num: u64 = text[..digits].parse().unwrap_or(if digits > 0 { u64::MAX } else { 0 });
    if digits > 0 {
        *rest = &text[digits..];
    }
    let mib = match rest.as_bytes().first().map(u8::to_ascii_uppercase) {
        Some(b'G') => num.wrapping_mul(1024),
        Some(b'M') => num,
        Some(b'K') => num / 1024,
        _ => return (num / (1 << 20)).wrapping_mul(u64::from(pages_per_mib())) as page_no_t,
    };
    *rest = &rest[1..];
    mib.wrapping_mul(u64::from(pages_per_mib())) as page_no_t
}

/// `parse_file_name`: the length of the name; a colon before a slash, or one of two, belongs to it.
fn parse_file_name(text: &str) -> usize {
    let b = text.as_bytes();
    let is_end = |i: &usize| b[*i] == b':' && (*i == 0 || !matches!(b.get(i + 1), Some(b'\\' | b'/' | b':')));
    (0..b.len()).find(is_end).unwrap_or(b.len())
}

fn strip(rest: &mut &str, prefix: &str) -> bool {
    let stripped = rest.strip_prefix(prefix);
    *rest = stripped.unwrap_or(rest);
    stripped.is_some()
}

impl SysTablespace {
    /// `parse_params`: `None` if the specification is wrong; the log has the reason. `home`: where relative files lie
    pub fn parse_params(name: &'static str, space_id: space_id_t, home: &str, spec: &str) -> Option<SysTablespace> {
        let wrong = |code: u32, text: String| {
            ib_log!(Error, code, &text);
            None
        };
        let invalid = |what: &str| format!("Invalid File Path Specification: '{spec}'{what}");
        let no_size = || invalid(". An invalid file size was specified.");
        let mut space = SysTablespace {
            name,
            space_id,
            files: Vec::new(),
            auto_extend_last_file: false,
            last_file_size_max: 0,
        };
        let mut rest = spec;
        while !rest.is_empty() {
            let (file, size) = rest.split_at(parse_file_name(rest));
            if file.is_empty() {
                let text = format!("File Path Specification '{spec}' is missing a file name.");
                return wrong(ER_IB_MSG_431, text);
            }
            if size.is_empty() {
                let text = format!("File Path Specification '{spec}' is missing a file size.");
                return wrong(ER_IB_MSG_432, text);
            }
            rest = &size[1..];
            let size = parse_units(&mut rest);
            if size == 0 {
                return wrong(ER_IB_MSG_433, no_size());
            }
            if strip(&mut rest, ":autoextend") {
                space.auto_extend_last_file = true;
                if strip(&mut rest, ":max:") {
                    space.last_file_size_max = parse_units(&mut rest);
                    if space.last_file_size_max < size {
                        return wrong(ER_IB_MSG_433, no_size());
                    }
                }
                if rest.starts_with(';') {
                    return wrong(
                        ER_IB_MSG_434,
                        invalid(". Only the last file defined can be 'autoextend'."),
                    );
                }
            }
            strip(&mut rest, "new");
            if strip(&mut rest, "raw") {
                // shortcut: raw devices are refused for the system tablespace too, until somebody has one.
                return wrong(ER_IB_MSG_435, invalid(" Tablespace doesn't support raw devices"));
            }
            space.files.push(sys_datafile_t {
                name: file.to_owned(),
                path: fil_path_make(home, file),
                size,
                exists: false,
            });
            if !strip(&mut rest, ";") && !rest.is_empty() {
                let good = &spec[..spec.len() - rest.len()];
                let text = format!("File Path Specification: '{spec}' has unrecognized characters after '{good}'");
                return wrong(ER_IB_MSG_436, text);
            }
        }
        if space.files.is_empty() {
            let text = format!("File Path Specification: '{spec}' must contain at least one data file definition");
            return wrong(ER_IB_MSG_437, text);
        }
        Some(space)
    }

    /// `intersection`: a file of one has the name of a file of the other.
    pub fn intersection(&self, other: &SysTablespace) -> bool {
        let is_same = |a: &sys_datafile_t, b: &sys_datafile_t| a.filename().eq_ignore_ascii_case(b.filename());
        self.files.iter().any(|a| other.files.iter().any(|b| is_same(a, b)))
    }

    pub fn get_sum_of_sizes(&self) -> page_no_t {
        self.files.iter().map(|f| f.size).fold(0, page_no_t::wrapping_add)
    }

    pub fn can_auto_extend_last_file(&self) -> bool {
        self.auto_extend_last_file
    }

    /// `delete_files`, of the temporary tablespace
    pub fn delete_files(&self) {
        for file in &self.files {
            if std::fs::remove_file(fil_system().path(&file.path)).is_ok() {
                let text = format!("Removed temporary tablespace data file: \"{}\"", file.name);
                ib_log!(Information, ER_IB_MSG_430, &text);
            }
        }
    }

    /// `check_file_status`: whether the file is there
    fn check_file_status(&self, file: &sys_datafile_t) -> DbResult<bool> {
        let path = fil_system().path(&file.path);
        let meta = match path.metadata() {
            Ok(meta) => meta,
            Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR)) => return Ok(false),
            Err(e) => {
                os_file_handle_error(&e, &file.path, "stat", false);
                let text = format!(
                    "os_file_get_status() failed on '{}'. Can't determine file permissions",
                    file.path
                );
                ib_log!(Error, ER_IB_MSG_445, &text);
                return Err(dberr_t::DB_ERROR);
            }
        };
        let (name, file) = (self.name, file.filename());
        let typ = meta.file_type();
        if !(typ.is_file() || typ.is_block_device() || typ.is_char_device()) {
            let text = format!("The {name} data file '{file}' is not a regular InnoDB data file.");
            ib_log!(Error, ER_IB_MSG_447, &text);
            return Err(dberr_t::DB_ERROR);
        }
        if std::fs::OpenOptions::new().read(true).write(true).open(path).is_err() {
            let text = format!("The {name} data file '{file}' must be writable");
            ib_log!(Error, ER_IB_MSG_446, &text);
            ib_log!(Error, ER_IB_MSG_453, &text);
            return Err(dberr_t::DB_ERROR);
        }
        Ok(true)
    }

    /// `check_file_spec`: whether the files are there that have to be, and no others. `min_size`: in bytes
    pub fn check_file_spec(&mut self, create_new_db: bool, min_size: u64) -> DbResult<()> {
        let name = self.name;
        let fail = |code: u32, text: String| {
            ib_log!(Error, code, &text);
            Err(dberr_t::DB_ERROR)
        };
        if self.files.len() >= 1000 {
            let n = self.files.len();
            let text = format!("There must be < 1000 data files in {name} but {n} have been defined.");
            return fail(ER_IB_MSG_451, text);
        }
        if u64::from(self.get_sum_of_sizes()) < min_size / srv_page_size() as u64 {
            let text = format!("Tablespace size must be at least {} MB", min_size >> 20);
            return fail(ER_IB_MSG_452, text);
        }
        for i in 0..self.files.len() {
            let exists = self.check_file_status(&self.files[i])?;
            self.files[i].exists = exists;
            let file = self.files[i].filename();
            if exists && create_new_db {
                let first = self.files[0].filename();
                let text = format!(
                    "The {name} data file '{first}' was not found but one of the other data files '{file}' exists."
                );
                return fail(ER_IB_MSG_454, text);
            }
            if !exists && i > 0 {
                let text = format!("Need to create a new {name} data file '{file}'.");
                ib_log!(Information, ER_IB_MSG_450, &text);
            } else if !exists && create_new_db && self.space_id == TRX_SYS_SPACE {
                let text =
                    format!("The first {name} data file '{file}' did not exist. A new tablespace will be created!");
                ib_log!(Information, ER_IB_MSG_449, &text);
            }
        }
        let least = fsp_extent_size(srv_page_size()) * 3;
        if self.files[0].size < least {
            let mib = (least as usize * srv_page_size()) >> 20;
            let file = self.files[0].filename();
            return fail(
                ER_IB_MSG_455,
                format!("The {name} data file '{file}' must be at least {mib} MB"),
            );
        }
        Ok(())
    }

    /// `check_size`: of a file that is there. The one that grows may be larger than it was made.
    fn check_size(&mut self, i: usize, len: u64) -> DbResult<()> {
        let pages = ((len >> 20) * u64::from(pages_per_mib())) as page_no_t;
        let (name, max, last) = (self.name, self.last_file_size_max, self.files.len() - 1);
        let file = &mut self.files[i];
        let (path, size) = (&file.path, file.size);
        if i == last && self.auto_extend_last_file {
            if size > pages || (max > 0 && max < pages) {
                let text = format!(
                    "The Auto-extending {name} data file '{path}' is of a different size {pages} pages (rounded down to MB) than \
                     specified in the .cnf file: initial {size} pages, max {max} (relevant if non-zero) pages!"
                );
                ib_log!(Error, ER_IB_MSG_438, &text);
                return Err(dberr_t::DB_ERROR);
            }
            file.size = pages;
        } else if size != pages {
            let text = format!(
                "The {name} data file '{path}' is of a different size {pages} pages (rounded down to MB) than the {size} pages \
                 specified in the .cnf file!"
            );
            ib_log!(Error, ER_IB_MSG_439, &text);
            return Err(dberr_t::DB_ERROR);
        }
        Ok(())
    }

    /// `set_size`: of a new file
    fn set_size(file: &sys_datafile_t, handle: &std::fs::File) -> DbResult<()> {
        let (path, mib) = (&file.path, file.size / pages_per_mib());
        let text = format!("Setting file '{path}' size to {mib} MB. Physically writing the file full; Please wait ...");
        ib_log!(Information, ER_IB_MSG_440, &text);
        if os_file_set_size(handle, 0, u64::from(file.size) * srv_page_size() as u64).is_err() {
            let text = format!("Could not set the file size of '{path}'. Probably out of disk space");
            ib_log!(Error, ER_IB_MSG_442, &text);
            return Err(dberr_t::DB_ERROR);
        }
        let text = format!("File '{path}' size is now {mib} MB.");
        ib_log!(Information, ER_IB_MSG_441, &text);
        Ok(())
    }

    /// `open_or_create`: makes the files that are missing, of an old data directory all but the first one, and the tablespace of all of
    /// them. Returns the pages of the new ones.
    pub fn open_or_create(
        &mut self,
        create_new_db: bool,
        flags: u32,
        purpose: fil_type_t,
    ) -> DbResult<(Arc<fil_space_t>, page_no_t)> {
        let mut sum_new_sizes = 0;
        for i in 0..self.files.len() {
            let file = &self.files[i];
            let create = !file.exists && (create_new_db || i > 0);
            let path = fil_system().path(&file.path);
            let handle = match os_file_create(&path, create, OS_DATA_FILE, false) {
                Ok(handle) => handle,
                Err(e) => {
                    os_file_handle_error(&e, &file.path, if create { "create" } else { "open" }, true);
                    os_file_get_last_error(&e, true);
                    let text = format!("Cannot open datafile '{}'", file.path);
                    ib_log!(Error, ER_IB_MSG_390, &text);
                    return Err(dberr_t::DB_CANNOT_OPEN_FILE);
                }
            };
            if create {
                Self::set_size(file, &handle)?;
                os_dir_flush(&path);
                sum_new_sizes += file.size;
                self.files[i].exists = true;
            } else {
                let len = handle.metadata().map_err(|e| os_file_error(&e))?.len();
                self.check_size(i, len)?;
            }
        }
        let space = fil_space_create(self.name, self.space_id, flags, purpose).ok_or(dberr_t::DB_ERROR)?;
        for file in &self.files {
            fil_node_create(&space, &file.path, file.size);
        }
        let _ = space.growth.set(sys_growth_t {
            auto_extend: self.auto_extend_last_file,
            last_file_size_max: self.last_file_size_max,
        });
        Ok((space, sum_new_sizes))
    }
}

/// `get_increment`: by how many pages a system tablespace grows. `None` if its last file has a fixed size.
pub fn sys_space_get_increment(space: &fil_space_t) -> Option<page_no_t> {
    let increment = sys_tablespace_auto_extend_increment.load(Relaxed) * pages_per_mib();
    let Some(growth) = space.growth.get() else {
        return Some(increment);
    };
    if !growth.auto_extend {
        return None;
    }
    if growth.last_file_size_max == 0 {
        return Some(increment);
    }
    let last = space.last_file_size() / pages_per_mib() * pages_per_mib();
    Some(increment.min(growth.last_file_size_max.saturating_sub(last)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_file_paths() {
        srv_page_size_set(16384);
        let parse = |spec| SysTablespace::parse_params("innodb_system", 0, "/home", spec);
        let all = |spec: &str| {
            let s = parse(spec)?;
            let files: Vec<_> = s.files.iter().map(|f| (f.path.clone(), f.size)).collect();
            Some((files, s.auto_extend_last_file, s.last_file_size_max))
        };
        let file = |path: &str, size| (path.to_owned(), size);
        assert_eq!(all("ibdata1:12M"), Some((vec![file("/home/ibdata1", 768)], false, 0)));
        assert_eq!(
            all("/a/b:1G;./c:2048k:autoextend:max:3M"),
            Some((vec![file("/a/b", 65536), file("./c", 128)], true, 192))
        );
        assert_eq!(all("d:/x:12582912"), Some((vec![file("/home/d:/x", 768)], false, 0)));
        for wrong in [
            "",
            "ibdata1",
            ":12M",
            "a:",
            "a:0M",
            "a:x",
            "a:12Mfoo",
            "a:20M:autoextend:max:13M",
            "a:5M:autoextend;b:5M",
            "a:3Gnewraw",
            "a:12M;:5M",
        ] {
            assert!(parse(wrong).is_none(), "{wrong}");
        }
        assert!(parse("x/a:5M").unwrap().intersection(&parse("b:5M;A:5M").unwrap()));
        assert!(!parse("a:5M").unwrap().intersection(&parse("b:5M").unwrap()));
    }
}
