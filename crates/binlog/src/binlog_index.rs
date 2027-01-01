// Copyright (c) 2023, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/binlog_index.cc.

//! The index: a file with the names of all logs, the oldest first.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;

/// `Binlog_index_monitor`
#[derive(Default)]
pub struct BinlogIndex {
    file_name: String,
    logs: Vec<String>,
}

/// Syncs the directory of the file, so that its name stays.
fn sync_dir(file_name: &str) -> io::Result<()> {
    let dir = file_name.rsplit_once('/').map_or(".", |(dir, _)| dir);
    File::open(if dir.is_empty() { "/" } else { dir })?.sync_all()
}

impl BinlogIndex {
    /// `open_index_file`. What a crash has left of a rewritten index, or of logs on their way in or out, is put right.
    pub fn open(file_name: &str) -> io::Result<BinlogIndex> {
        let mut index = BinlogIndex {
            file_name: file_name.to_owned(),
            logs: Vec::new(),
        };
        let crash_safe = index.crash_safe_name();
        if fs::exists(&crash_safe)? && !fs::exists(file_name)? {
            fs::rename(&crash_safe, file_name)?;
        }
        let _ = fs::remove_file(&crash_safe);
        let text = match fs::read_to_string(file_name) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e),
        };
        index.logs = text.lines().filter(|l| !l.is_empty()).map(str::to_owned).collect();
        if text.is_empty() {
            index.write()?;
        }
        // `purge_index_entry(nullptr, …)`: a log that is named there and not in the index was being made or removed.
        let register = index.purge_name();
        if let Ok(names) = fs::read_to_string(&register) {
            for name in names.lines().filter(|n| !index.logs.iter().any(|l| l == n)) {
                let _ = fs::remove_file(name);
            }
            fs::remove_file(&register)?;
        }
        Ok(index)
    }

    fn crash_safe_name(&self) -> String {
        format!("{}_crash_safe", self.file_name)
    }

    fn purge_name(&self) -> String {
        format!(
            "{}.~rec~",
            self.file_name.strip_suffix(".index").unwrap_or(&self.file_name)
        )
    }

    pub fn logs(&self) -> &[String] {
        &self.logs
    }

    /// `find_log_pos`: a log by the last part of its name (`compare_log_name`)
    pub fn position(&self, name: &str) -> Option<usize> {
        let base = |name: &str| name.rsplit('/').next().map(str::to_owned);
        let wanted = base(name);
        self.logs.iter().position(|l| base(l) == wanted)
    }

    /// Writes all names into a new file, which takes the place of the old one.
    fn write(&self) -> io::Result<()> {
        let name = self.crash_safe_name();
        let mut file = create(&name)?;
        let text: String = self.logs.iter().flat_map(|l| [l.as_str(), "\n"]).collect();
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        fs::rename(&name, &self.file_name)?;
        sync_dir(&self.file_name)
    }

    /// `register_purge_index_entry`, `sync_purge_index_file`: after a crash the logs are removed unless the index has them.
    pub fn register(&self, names: &[String]) -> io::Result<()> {
        let mut file = create(&self.purge_name())?;
        for name in names {
            writeln!(file, "{name}")?;
        }
        file.sync_all()
    }

    pub fn forget_register(&self) {
        let _ = fs::remove_file(self.purge_name());
    }

    /// `add_log_to_index`
    pub fn add(&mut self, name: &str) -> io::Result<()> {
        self.logs.push(name.to_owned());
        self.write()
    }

    /// `remove_logs_outside_range_from_index`: the first `n` go, the files too. Gives how many bytes they had.
    pub fn purge(&mut self, n: usize, mut failed: impl FnMut(&str, &io::Error)) -> io::Result<u64> {
        let gone: Vec<String> = self.logs.drain(..n).collect();
        let written = self.register(&gone).and_then(|()| self.write());
        if let Err(e) = written {
            self.logs.splice(..0, gone);
            self.forget_register();
            return Err(e);
        }
        let mut bytes = 0;
        for name in &gone {
            bytes += fs::metadata(name).map_or(0, |m| m.len());
            if let Err(e) = fs::remove_file(name) {
                failed(name, &e);
            }
        }
        self.forget_register();
        Ok(bytes)
    }

    /// RESET: no log is left, and the index file neither, unless `goes_on` says of a file that is not to be removed that this is the end.
    pub fn delete(&mut self, mut goes_on: impl FnMut(&str, &io::Error) -> bool) {
        for name in self.logs.iter().chain([&self.file_name]) {
            if let Err(e) = fs::remove_file(name)
                && !goes_on(name, &e)
            {
                return;
            }
        }
        self.logs.clear();
    }
}

/// A new file with the rights that MySQL gives its logs
pub fn create(name: &str) -> io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o640)
        .open(name)
}
