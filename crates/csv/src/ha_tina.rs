// Copyright (c) 2003, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/csv/ha_tina.cc, storage/csv/ha_tina.h, storage/csv/transparent_file.cc.

use errors::HaError;
use handler::*;
use parking_lot::Mutex;
use session::{CheckFields, Thd};
use std::any::Any;
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::FileExt;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, LazyLock};
use strings::SqlString;

/// `TINA_CHECK_HEADER`, `TINA_VERSION`, `META_BUFFER_SIZE`
const TINA_CHECK_HEADER: u8 = 254;
const TINA_VERSION: u8 = 1;
const META_BUFFER_SIZE: usize = 35;

const CSV_EXT: &str = ".CSV";
const CSN_EXT: &str = ".CSN";
const CSM_EXT: &str = ".CSM";

/// `TINA_SHARE`: a table, for all who have it open.
#[derive(Debug)]
struct TinaShare {
    name: String,
    lock: Arc<ThrLock>,
    /// How far the file has whole rows that others may read.
    saved_data_file_length: Arc<AtomicU64>,
    state: Mutex<State>,
}

/// `tina_get_status` and the like: rows are added while others read, who see the file as long as it was when they got the lock.
#[derive(Debug)]
struct TinaStatus(Arc<AtomicU64>);

impl ThrLockStatus for TinaStatus {
    fn check_status(&self) -> bool {
        false
    }

    fn get_status(&self) -> LockedStatus {
        Arc::new(AtomicU64::new(self.0.load(Relaxed)))
    }

    fn update_status(&self, status: &LockedStatus) {
        if let Some(length) = status.downcast_ref::<AtomicU64>() {
            self.0.store(length.load(Relaxed), Relaxed);
        }
    }
}

#[derive(Debug, Default)]
struct State {
    use_count: u32,
    rows_recorded: u64,
    crashed: bool,
    meta_file: Option<File>,
    write_file: Option<File>,
    /// It grows when another file takes the place of the old one.
    data_file_version: u32,
}

/// `tina_open_tables`
static OPEN_TABLES: LazyLock<Mutex<HashMap<String, Arc<TinaShare>>>> = LazyLock::new(Mutex::default);

fn ha_error(e: &io::Error) -> HaError {
    HaError(e.raw_os_error().unwrap_or(-1))
}

/// `write_meta_file`
fn write_meta_file(file: &File, rows: u64, dirty: bool) -> io::Result<()> {
    let mut meta = [0; META_BUFFER_SIZE];
    (meta[0], meta[1], meta[META_BUFFER_SIZE - 1]) = (TINA_CHECK_HEADER, TINA_VERSION, dirty.into());
    meta[2..10].copy_from_slice(&rows.to_le_bytes());
    file.write_all_at(&meta, 0)?;
    file.sync_all()
}

/// `read_meta_file`: the number of rows; `None` if the table was not closed in order.
fn read_meta_file(file: &File) -> Option<u64> {
    let mut meta = [0; META_BUFFER_SIZE];
    file.read_exact_at(&mut meta, 0).ok()?;
    let is_right = meta[0] == TINA_CHECK_HEADER && meta[META_BUFFER_SIZE - 1] == 0;
    is_right.then(|| u64::from_le_bytes(meta[2..10].try_into().expect("eight bytes")))
}

impl TinaShare {
    fn path(&self, extension: &str) -> String {
        format!("{}{extension}", self.name)
    }

    fn open_meta_file(&self) -> Option<File> {
        let mut options = OpenOptions::new();
        let options = options.read(true).write(true).create(true).truncate(false);
        options.open(self.path(CSM_EXT)).ok()
    }

    /// `get_share`
    fn get(thd: &mut Thd, name: &str) -> HaResult<Arc<TinaShare>> {
        let mut tables = OPEN_TABLES.lock();
        if let Some(share) = tables.get(name) {
            share.state.lock().use_count += 1;
            return Ok(share.clone());
        }
        let length = Arc::new(AtomicU64::new(0));
        let share = TinaShare {
            name: name.to_owned(),
            lock: ThrLock::with_status(Box::new(TinaStatus(length.clone()))),
            saved_data_file_length: length,
            state: Mutex::default(),
        };
        let path = share.path(CSV_EXT);
        let data = std::fs::metadata(&path).map_err(|e| {
            let error = ha_error(&e);
            let _ = thd.my_error(
                errors::EE_STAT,
                &[(&path).into(), error.0.into(), (&error.text()).into()],
            );
            HaError::OUT_OF_MEM
        })?;
        share.saved_data_file_length.store(data.len(), Relaxed);
        {
            let mut state = share.state.lock();
            state.use_count = 1;
            state.meta_file = share.open_meta_file();
            match state.meta_file.as_ref().and_then(read_meta_file) {
                Some(rows) => state.rows_recorded = rows,
                None => state.crashed = true,
            }
        }
        let share = Arc::new(share);
        tables.insert(name.to_owned(), share.clone());
        Ok(share)
    }

    /// `free_share`: the last one who closes the table writes how many rows it has.
    fn free(&self) {
        let mut tables = OPEN_TABLES.lock();
        let mut state = self.state.lock();
        state.use_count -= 1;
        if state.use_count == 0 {
            if let Some(file) = &state.meta_file {
                let _ = write_meta_file(file, state.rows_recorded, state.crashed);
            }
            tables.remove(&self.name);
        }
    }
}

impl State {
    /// `init_tina_writer`: from the first change on the table counts as not closed in order.
    fn writer(&mut self, share: &TinaShare) -> HaResult<&mut File> {
        if self.write_file.is_none() {
            if let Some(file) = &self.meta_file {
                let _ = write_meta_file(file, self.rows_recorded, true);
            }
            let opened = OpenOptions::new().append(true).open(share.path(CSV_EXT));
            self.write_file = Some(opened.map_err(|e| {
                self.crashed = true;
                ha_error(&e)
            })?);
        }
        Ok(self.write_file.as_mut().expect("just opened"))
    }
}

/// `Transparent_file`: a window on a file.
#[derive(Debug, Default)]
struct TransparentFile {
    buff: Vec<u8>,
    lower_bound: u64,
}

impl TransparentFile {
    /// `get_value`; 0 behind the end.
    #[inline]
    fn get_value(&mut self, file: &File, offset: u64) -> u8 {
        let at = offset.wrapping_sub(self.lower_bound) as usize;
        if let Some(&byte) = self.buff.get(at) {
            return byte;
        }
        self.buff.resize(4096, 0);
        let read = file.read_at(&mut self.buff, offset).unwrap_or(0);
        self.buff.truncate(read);
        self.lower_bound = offset;
        self.buff.first().copied().unwrap_or(0)
    }

    fn clear(&mut self) {
        self.buff.clear();
    }
}

#[derive(Debug, Default)]
pub struct TinaHton;

impl Handlerton for TinaHton {
    fn name(&self) -> &'static str {
        "CSV"
    }
    fn comment(&self) -> &'static str {
        "CSV storage engine"
    }
    fn db_type(&self) -> u8 {
        DB_TYPE_CSV_DB
    }
    fn flags(&self) -> u32 {
        HTON_CAN_RECREATE | HTON_SUPPORT_LOG_TABLES | HTON_NO_PARTITION
    }
    fn create_handler(&self, _: bool) -> Box<dyn Handler> {
        Box::new(HaTina::default())
    }

    fn create_table(
        &self,
        thd: &mut Thd,
        name: &str,
        share: &Arc<TableShare>,
        _: &HaCreateInfo,
        _: &mut dyn Any,
    ) -> HaResult<()> {
        if share.fields.iter().any(Field::is_nullable) {
            let _ = thd.my_error(errors::ER_CHECK_NOT_IMPLEMENTED, &["nullable columns".into()]);
            return Err(HaError::UNSUPPORTED);
        }
        let create = |extension| File::create(format!("{name}{extension}"));
        let created = create(CSM_EXT).and_then(|meta| {
            let _ = write_meta_file(&meta, 0, false);
            create(CSV_EXT)
        });
        created.map(|_| ()).map_err(|_| HaError(-1))
    }

    /// `handler::delete_table`: all files that are there.
    fn delete_table(&self, _: &mut Thd, name: &str, _: &dyn Any) -> HaResult<()> {
        let removed = [CSV_EXT, CSM_EXT].map(|extension| std::fs::remove_file(format!("{name}{extension}")));
        match removed {
            [Err(data), Err(_)] => Err(ha_error(&data)),
            _ => Ok(()),
        }
    }

    fn rename_table(&self, _: &mut Thd, from: &str, to: &str, _: &dyn Any, _: &mut dyn Any) -> HaResult<()> {
        for extension in [CSV_EXT, CSM_EXT] {
            let renamed = std::fs::rename(format!("{from}{extension}"), format!("{to}{extension}"));
            renamed.map_err(|e| ha_error(&e))?;
        }
        Ok(())
    }
}

/// `ha_tina`
#[derive(Default)]
pub struct HaTina {
    open: Option<Open>,
    stats: HaStatistics,
    records_is_known: bool,
}

struct Open {
    share: Arc<TinaShare>,
    lock: ThrLockData,
    data_file: File,
    data_file_version: u32,
    /// How far this statement reads.
    file_length: u64,
    current_position: u64,
    next_position: u64,
    file_buff: TransparentFile,
    /// A row as it is written, or a value as it is read.
    buffer: SqlString,
    /// `chain`: from where to where rows are gone.
    chain: Vec<(u64, u64)>,
    update_temp_file: Option<File>,
    temp_file_length: u64,
}

impl Open {
    /// `local_saved_data_file_length`: how far the file has whole rows for who holds the lock; without one, for all.
    fn local_length(&self) -> &AtomicU64 {
        let own = self.lock.status.as_ref().and_then(|status| status.downcast_ref());
        own.unwrap_or(&self.share.saved_data_file_length)
    }

    /// `encode_quote`
    fn encode_quote(&mut self, cx: &mut HaContext, row: &Record) -> HaResult<Vec<u8>> {
        let mut line = Vec::new();
        for field in &cx.share.fields {
            self.buffer.clear();
            let _ = field.val_str_into(cx.thd, row, &mut self.buffer);
            let value = self.buffer.as_bytes();
            if field.str_needs_quotes() {
                line.push(b'"');
                for &c in value {
                    match c {
                        b'"' => line.extend(b"\\\""),
                        b'\r' => line.extend(b"\\r"),
                        b'\\' => line.extend(b"\\\\"),
                        b'\n' => line.extend(b"\\n"),
                        c => line.push(c),
                    }
                }
                line.push(b'"');
            } else {
                line.extend_from_slice(value);
            }
            line.push(b',');
        }
        line.pop();
        line.push(b'\n');
        Ok(line)
    }

    /// `chain_append`: the current row is gone.
    fn chain_append(&mut self) {
        match self.chain.last_mut() {
            Some((_, end)) if *end == self.current_position => *end = self.next_position,
            _ => self.chain.push((self.current_position, self.next_position)),
        }
    }

    /// `find_eoln_buff`: the end of the current line and the length of what ends it. A line that is empty at the very start is none.
    fn find_eoln(&mut self) -> Option<(u64, u64)> {
        for x in self.current_position..self.file_length {
            let length = match self.file_buff.get_value(&self.data_file, x) {
                b'\n' => 1,
                b'\r' if x + 1 == self.file_length => 1,
                b'\r' if self.file_buff.get_value(&self.data_file, x + 1) != b'\n' => 1,
                b'\r' => 2,
                _ => continue,
            };
            return (x > 0).then_some((x, length));
        }
        None
    }

    /// `find_current_row`: reads the row at `current_position`.
    fn find_current_row(&mut self, cx: &mut HaContext, row: &mut Record, read_all: bool) -> HaResult<()> {
        let (end, eoln_length) = self.find_eoln().ok_or(HaError::END_OF_FILE)?;
        row.buf[..cx.share.null_bytes as usize].fill(0);
        let mut at = self.current_position;
        let crashed = Err(HaError::CRASHED_ON_USAGE);
        let mut value = Vec::new();
        for field in &cx.share.fields {
            value.clear();
            if at >= end {
                return crashed;
            }
            let mut get = |at| self.file_buff.get_value(&self.data_file, at);
            let is_quoted = get(at) == b'"';
            at += u64::from(is_quoted);
            while at < end {
                let c = get(at);
                if is_quoted && c == b'"' && (at == end - 1 || get(at + 1) == b',') {
                    at += 2;
                    break;
                }
                if !is_quoted && c == b',' {
                    at += 1;
                    break;
                }
                if c == b'\\' && at != end - 1 {
                    at += 1;
                    match get(at) {
                        b'r' => value.push(b'\r'),
                        b'n' => value.push(b'\n'),
                        c @ (b'\\' | b'"') => value.push(c),
                        c => value.extend([b'\\', c]),
                    }
                } else {
                    // The quote at the end is missing, or stands alone.
                    if at == end - 1 && (is_quoted || c == b'"') {
                        return crashed;
                    }
                    value.push(c);
                }
                at += 1;
            }
            if read_all || cx.read_set.is_set(field.field_index.into()) {
                let is_enum = field.real_type() == FieldType::Enum;
                let level = if is_enum {
                    CheckFields::Ignore
                } else {
                    CheckFields::Warn
                };
                let saved = std::mem::replace(&mut cx.thd.check_for_truncated_fields, level);
                let status = field.store_str(cx.thd, row, &value, field.charset);
                cx.thd.check_for_truncated_fields = saved;
                if status != TypeConversionStatus::Ok && !is_enum {
                    return crashed;
                }
            }
        }
        self.next_position = end + eoln_length;
        Ok(())
    }

    /// `init_data_file`: another file may have taken the place of the one that is open.
    fn init_data_file(&mut self) -> io::Result<()> {
        let version = self.share.state.lock().data_file_version;
        if self.data_file_version != version {
            self.data_file_version = version;
            self.data_file = File::open(self.share.path(CSV_EXT))?;
        }
        self.file_buff.clear();
        Ok(())
    }

    /// `open_update_temp_file_if_needed`
    fn update_temp_file(&mut self) -> HaResult<&mut File> {
        if self.update_temp_file.is_none() {
            let mut options = OpenOptions::new();
            let options = options.read(true).write(true).create(true).truncate(true);
            let opened = options.open(self.share.path(CSN_EXT));
            self.update_temp_file = Some(opened.map_err(|_| HaError(-1))?);
            self.temp_file_length = 0;
        }
        Ok(self.update_temp_file.as_mut().expect("just opened"))
    }

    /// The end of `rnd_end`: what stays of the old file goes behind the changed rows, and the new file takes its place.
    fn replace_data_file(&mut self) -> io::Result<()> {
        self.chain.sort_unstable();
        let length = self.data_file.metadata()?.len();
        let mut file = self
            .update_temp_file()
            .map_err(|_| io::Error::other("no file"))?
            .try_clone()?;
        let mut from = 0;
        let ends = std::mem::take(&mut self.chain).into_iter().chain([(length, length)]);
        let mut piece = vec![0; 1 << 16];
        for (hole, next) in ends {
            while from < hole {
                let n = piece.len().min((hole - from) as usize);
                self.data_file.read_exact_at(&mut piece[..n], from)?;
                file.write_all(&piece[..n])?;
                from += n as u64;
                self.temp_file_length += n as u64;
            }
            from = next;
        }
        file.sync_all()?;
        self.update_temp_file = None;
        let mut state = self.share.state.lock();
        state.write_file = None;
        std::fs::rename(self.share.path(CSN_EXT), self.share.path(CSV_EXT))?;
        self.data_file = File::open(self.share.path(CSV_EXT))?;
        state.data_file_version += 1;
        self.data_file_version = state.data_file_version;
        if let Some(meta) = &state.meta_file {
            let _ = write_meta_file(meta, state.rows_recorded, false);
        }
        drop(state);
        self.file_length = self.temp_file_length;
        self.local_length().store(self.file_length, Relaxed);
        Ok(())
    }
}

impl HaTina {
    fn file(&mut self) -> &mut Open {
        self.open.as_mut().expect("the table is open")
    }

    /// Goes through all rows: how many there are, and the error that ended it.
    fn count_rows(&mut self, cx: &mut HaContext) -> (u64, HaError) {
        let mut row = cx.share.new_record();
        let file = self.file();
        file.file_length = file.share.saved_data_file_length.load(Relaxed);
        (file.current_position, file.next_position) = (0, 0);
        let mut rows = 0;
        loop {
            if let Err(e) = file.find_current_row(cx, &mut row, true) {
                return (rows, e);
            }
            rows += 1;
            file.current_position = file.next_position;
        }
    }
}

impl Drop for HaTina {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

impl Handler for HaTina {
    fn table_type(&self) -> &'static str {
        "CSV"
    }
    fn table_flags(&self, _: &Thd) -> TableFlags {
        HA_NO_TRANSACTIONS | HA_NO_AUTO_INCREMENT | HA_BINLOG_ROW_CAPABLE | HA_BINLOG_STMT_CAPABLE | HA_CAN_REPAIR
    }
    fn index_flags(&self, _: &TableShare, _: u32, _: u32, _: bool) -> IndexFlags {
        0
    }
    fn ref_length(&self) -> u32 {
        8
    }

    fn open(&mut self, cx: &mut HaContext, name: &str, flags: u32) -> HaResult<()> {
        let share = TinaShare::get(cx.thd, name)?;
        let (crashed, version) = {
            let state = share.state.lock();
            (state.crashed, state.data_file_version)
        };
        if crashed && flags & HA_OPEN_FOR_REPAIR == 0 {
            share.free();
            return Err(HaError::CRASHED_ON_USAGE);
        }
        let data_file = File::open(share.path(CSV_EXT)).map_err(|e| {
            share.free();
            ha_error(&e)
        })?;
        self.open = Some(Open {
            lock: ThrLockData::new(share.lock.clone()),
            data_file,
            data_file_version: version,
            file_length: 0,
            current_position: 0,
            next_position: 0,
            file_buff: TransparentFile::default(),
            buffer: SqlString::default(),
            chain: Vec::new(),
            update_temp_file: None,
            temp_file_length: 0,
            share,
        });
        Ok(())
    }

    fn close(&mut self) -> HaResult<()> {
        if let Some(mut open) = self.open.take() {
            open.lock.unlock();
            open.share.free();
        }
        Ok(())
    }

    fn store_lock(&mut self, _: &mut Thd, lock_type: ThrLockType) -> Option<&mut ThrLockData> {
        let lock = &mut self.file().lock;
        if lock_type != ThrLockType::Ignore && lock.lock_type == ThrLockType::Unlock {
            lock.lock_type = lock_type;
        }
        Some(lock)
    }

    fn write_row(&mut self, cx: &mut HaContext, row: &mut Record) -> HaResult<()> {
        let file = self.file();
        if file.share.state.lock().crashed {
            return Err(HaError::CRASHED_ON_USAGE);
        }
        cx.status().ha_write_count.add(1);
        let line = file.encode_quote(cx, row)?;
        let share = file.share.clone();
        let mut state = share.state.lock();
        if let Err(e) = state.writer(&share)?.write_all(&line) {
            let _ = session::io_cache::file_error(cx.thd, errors::EE_WRITE, &share.path(CSV_EXT), &e);
            return Err(HaError(-1));
        }
        state.rows_recorded += 1;
        drop(state);
        file.local_length().fetch_add(line.len() as u64, Relaxed);
        self.stats.records += 1;
        Ok(())
    }

    fn update_row(&mut self, cx: &mut HaContext, _: &Record, new: &mut Record) -> HaResult<()> {
        cx.status().ha_update_count.add(1);
        let file = self.file();
        let line = file.encode_quote(cx, new)?;
        file.chain_append();
        file.update_temp_file()?.write_all(&line).map_err(|_| HaError(-1))?;
        file.temp_file_length += line.len() as u64;
        Ok(())
    }

    fn delete_row(&mut self, cx: &mut HaContext, _: &Record) -> HaResult<()> {
        cx.status().ha_delete_count.add(1);
        let file = self.file();
        file.chain_append();
        file.share.state.lock().rows_recorded -= 1;
        self.stats.records = self.stats.records.wrapping_sub(1);
        Ok(())
    }

    fn rnd_init(&mut self, _: &mut HaContext, _: bool) -> HaResult<()> {
        let file = self.file();
        let crashed = file.share.state.lock().crashed;
        if crashed || file.init_data_file().is_err() {
            return Err(HaError::CRASHED_ON_USAGE);
        }
        file.file_length = file.local_length().load(Relaxed);
        (file.current_position, file.next_position) = (0, 0);
        file.chain.clear();
        self.stats.records = 0;
        self.records_is_known = false;
        Ok(())
    }

    fn rnd_next(&mut self, cx: &mut HaContext, buf: &mut Record) -> HaResult<()> {
        let file = self.file();
        if file.share.state.lock().crashed {
            return Err(HaError::CRASHED_ON_USAGE);
        }
        cx.status().ha_read_rnd_next_count.add(1);
        file.current_position = file.next_position;
        if file.file_length == 0 {
            return Err(HaError::END_OF_FILE);
        }
        // An UPDATE writes the whole row again.
        let read_all = cx.write_set.count() > 0;
        file.find_current_row(cx, buf, read_all)?;
        self.stats.records += 1;
        Ok(())
    }

    fn position(&mut self, _: &TableShare, _: &Record, pos: &mut Vec<u8>) {
        pos.clear();
        pos.extend(self.file().current_position.to_be_bytes());
    }

    fn rnd_pos(&mut self, cx: &mut HaContext, buf: &mut Record, pos: &[u8]) -> HaResult<()> {
        cx.status().ha_read_rnd_count.add(1);
        let file = self.file();
        file.current_position = u64::from_be_bytes(pos[..8].try_into().expect("eight bytes"));
        let read_all = cx.write_set.count() > 0;
        file.find_current_row(cx, buf, read_all)
    }

    fn rnd_end(&mut self) -> HaResult<()> {
        self.records_is_known = true;
        let file = self.file();
        if file.chain.is_empty() {
            return Ok(());
        }
        file.replace_data_file().map_err(|_| {
            file.update_temp_file = None;
            HaError(-1)
        })
    }

    /// The optimizer is told of two rows at least, since nobody has counted them.
    fn info(&mut self, _: &mut HaContext, _: u32) -> HaResult<()> {
        if !self.records_is_known && self.stats.records < 2 {
            self.stats.records = 2;
        }
        Ok(())
    }

    fn stats(&self) -> &HaStatistics {
        &self.stats
    }

    fn delete_all_rows(&mut self, _: &mut HaContext) -> HaResult<()> {
        if !self.records_is_known {
            return Err(HaError::WRONG_COMMAND);
        }
        let file = self.open.as_mut().expect("the table is open");
        let share = file.share.clone();
        let mut state = share.state.lock();
        let emptied = state.writer(&share)?.set_len(0);
        self.stats.records = 0;
        (state.rows_recorded, file.file_length) = (0, 0);
        drop(state);
        file.local_length().store(0, Relaxed);
        emptied.map_err(|e| ha_error(&e))
    }

    fn scan_time(&self) -> f64 {
        (self.stats.records + self.stats.deleted) as f64 / 20.0 + 10.0
    }

    fn is_crashed(&self) -> bool {
        self.open.as_ref().is_some_and(|file| file.share.state.lock().crashed)
    }

    fn auto_repair(&self) -> bool {
        true
    }

    fn check_and_repair(&mut self, cx: &mut HaContext) -> bool {
        self.repair(cx, 0) == HaAdmin::Ok
    }

    fn check(&mut self, cx: &mut HaContext, _: u32) -> HaAdmin {
        if self.file().init_data_file().is_err() {
            return HaAdmin::Failed;
        }
        let expected = self.file().share.state.lock().rows_recorded;
        let (rows, end) = self.count_rows(cx);
        if end != HaError::END_OF_FILE || rows != expected {
            self.file().share.state.lock().crashed = true;
            return HaAdmin::Corrupt;
        }
        HaAdmin::Ok
    }

    /// `repair`: the rows up to the first that cannot be read stay.
    fn repair(&mut self, cx: &mut HaContext, _: u32) -> HaAdmin {
        let share = self.file().share.clone();
        let meta_file = share.open_meta_file();
        let has_meta_file = meta_file.is_some();
        let length = {
            let mut state = share.state.lock();
            state.crashed |= !has_meta_file;
            state.meta_file = meta_file;
            share.saved_data_file_length.load(Relaxed)
        };
        if !has_meta_file || self.file().init_data_file().is_err() {
            return HaAdmin::Failed;
        }
        if length == 0 {
            let mut state = share.state.lock();
            (state.rows_recorded, state.crashed) = (0, false);
            return HaAdmin::Ok;
        }
        let (rows, end) = self.count_rows(cx);
        share.state.lock().rows_recorded = rows;
        if end != HaError::END_OF_FILE {
            let file = self.file();
            // All behind the good rows is one hole.
            let length = file.data_file.metadata().map_or(0, |m| m.len());
            file.chain = vec![(file.current_position, length)];
            if file.replace_data_file().is_err() {
                return HaAdmin::Failed;
            }
        }
        share.state.lock().crashed = false;
        HaAdmin::Ok
    }
}
