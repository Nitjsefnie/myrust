// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/handler.cc.

//! What MySQL's `handler` does around the calls of an engine: the `ha_…` functions of an opened table, ranges, AUTO_INCREMENT, and the
//! messages of an engine's errors.
//!
//! Not here: `ha_commit_trans` and its kind, the rows of the binary log, multi-range reads and the costs that need the cost model.

use crate::table_psi::TableIo;
use crate::*;
use error_log::{ERROR_LEVEL, log_err};
use errors::HaError;
use session::{MODE_NO_AUTO_VALUE_ON_ZERO, Reported, Thd};
use std::cmp::Ordering;
use std::sync::OnceLock;

/// One way to go to a row of the active index.
#[derive(Clone, Copy, Debug)]
pub enum IndexRead<'a> {
    Key(KeyRange<'a>),
    /// `index_read_last_map`
    Last(KeyRange<'a>),
    Next,
    Prev,
    FirstRow,
    LastRow,
    NextSame(&'a [u8]),
}

/// The result of a read when computing a generated column failed: `update_generated_read_fields` answers 1.
const GENERATED_COLUMN_FAILED: HaError = HaError(1);

/// What the binary log does with a changed row; `before` and `after` are places in `record`. Brought at the start, if there is a log.
pub static BINLOG_LOG_ROW: OnceLock<fn(&mut Thd, &Table, Option<usize>, Option<usize>) -> Result<(), Reported>> =
    OnceLock::new();

impl Table {
    /// The engine, what it may see of the table, and the records, apart from each other.
    #[inline]
    pub fn parts<'a>(&'a mut self, thd: &'a mut Thd) -> (&'a mut dyn Handler, HaContext<'a>, &'a mut [Record; 2]) {
        let cx = HaContext {
            thd,
            share: &self.share,
            read_set: &self.read_set,
            write_set: &self.write_set,
            key_read: self.key_read,
            state: &mut self.state,
            next_number_field: self.next_number_field,
            autoinc_is_explicit: self.autoinc_field_has_explicit_non_null_value.get(),
            index_cond: None,
            part_info: self.part_info.as_deref_mut(),
        };
        (&mut *self.file, cx, &mut self.record)
    }

    /// `set_row_status_from_handler`, after the virtual columns of the row have been computed. `idx` is the index it was read from.
    #[inline]
    fn after_read(&mut self, thd: &mut Thd, record: usize, idx: u32, mut read: HaResult<()>) -> HaResult<()> {
        if read.is_ok() && self.generators.is_some() {
            read = self.update_generated_read_fields(thd, record, idx);
        }
        self.status = if read.is_ok() { 0 } else { STATUS_NOT_FOUND };
        self.null_row = false;
        read
    }

    #[cold]
    fn update_generated_read_fields(&mut self, thd: &mut Thd, record: usize, idx: u32) -> HaResult<()> {
        if thd.check_error().is_err() {
            return Err(GENERATED_COLUMN_FAILED);
        }
        // An index has the values of its virtual columns.
        if idx != MAX_KEY && self.key_read {
            return Ok(());
        }
        let generators = self.generators.as_mut().expect("asked by the caller");
        let updated = generators.update_generated_columns(thd, &mut self.record[record], &self.read_set, true);
        updated.map_err(|_: Reported| GENERATED_COLUMN_FAILED)
    }

    pub fn ha_rnd_init(&mut self, thd: &mut Thd, scan: bool) -> HaResult<()> {
        self.set_partition_read_set();
        self.state.end_range = None;
        let (file, mut cx, _) = self.parts(thd);
        let result = file.rnd_init(&mut cx, scan);
        self.state.inited = if result.is_ok() { Inited::Rnd } else { Inited::None };
        result
    }

    /// `set_partition_read_set`: who changes rows has to know which partition they are in.
    fn set_partition_read_set(&mut self) {
        let Some(part_info) = self
            .part_info
            .as_ref()
            .filter(|_| self.state.lock_type == ExternalLock::Write)
        else {
            return;
        };
        let fields = &part_info.info.full_part_field_set;
        if fields.overlaps(&self.write_set) {
            self.read_set.set_all();
        } else if fields.is_subset(&self.read_set) {
            return;
        } else {
            self.read_set.union(fields);
            for field in fields.iter().map(|f| &self.share.fields[f as usize]) {
                if let Some(generator) = field.gcol_info.as_ref().filter(|_| field.is_virtual_gcol()) {
                    self.read_set.union(&generator.base_columns);
                }
            }
        }
        self.file.column_bitmaps_signal();
    }

    pub fn ha_rnd_end(&mut self) -> HaResult<()> {
        self.state.inited = Inited::None;
        self.state.end_range = None;
        self.psi.flush();
        self.file.rnd_end()
    }

    #[inline]
    pub fn ha_rnd_next(&mut self, thd: &mut Thd) -> HaResult<()> {
        let wait = self.psi.start_fetch(MAX_KEY);
        let (file, mut cx, record) = self.parts(thd);
        let read = file.rnd_next(&mut cx, &mut record[0]);
        self.psi.end_fetch(wait, MAX_KEY, read.is_ok(), thd);
        self.after_read(thd, 0, MAX_KEY, read)
    }

    /// Reads the row at `pos` into `record[record]`.
    pub fn ha_rnd_pos(&mut self, thd: &mut Thd, record: usize, pos: &[u8]) -> HaResult<()> {
        let wait = self.psi.start_fetch(MAX_KEY);
        let (file, mut cx, records) = self.parts(thd);
        let read = file.rnd_pos(&mut cx, &mut records[record], pos);
        self.psi.end_fetch(wait, MAX_KEY, read.is_ok(), thd);
        self.after_read(thd, record, MAX_KEY, read)
    }

    /// `position(record[0])`: `self.position` is where the current row stands (`handler::ref`).
    pub fn position(&mut self) {
        self.file.position(&self.share, &self.record[0], &mut self.position);
    }

    pub fn ha_index_init(&mut self, thd: &mut Thd, idx: u32, sorted: bool) -> HaResult<()> {
        self.set_partition_read_set();
        self.state.end_range = None;
        self.state.active_index = idx;
        let (file, mut cx, _) = self.parts(thd);
        file.index_init(&mut cx, idx, sorted)?;
        self.state.inited = Inited::Index;
        Ok(())
    }

    pub fn ha_index_end(&mut self) -> HaResult<()> {
        self.state.inited = Inited::None;
        self.state.end_range = None;
        self.state.active_index = MAX_KEY;
        self.psi.flush();
        self.file.index_end()
    }

    pub fn ha_index_or_rnd_end(&mut self) -> HaResult<()> {
        match self.state.inited {
            Inited::Index => self.ha_index_end(),
            Inited::Rnd => self.ha_rnd_end(),
            _ => Ok(()),
        }
    }

    /// A read of the active index into `record[0]`; `cond` is the condition that the engine has taken for it, if it has.
    #[inline]
    pub fn ha_index(&mut self, thd: &mut Thd, how: IndexRead, cond: Option<&mut IndexCondition>) -> HaResult<()> {
        let idx = self.state.active_index;
        let wait = self.psi.start_fetch(idx);
        // Looking for a key counts, whether it is there or not.
        let is_search = matches!(how, IndexRead::Key(_) | IndexRead::Last(_));
        let (file, mut cx, records) = self.parts(thd);
        cx.index_cond = match cond {
            Some(cond) => Some(cond),
            None => None,
        };
        let buf = &mut records[0];
        let read = match how {
            IndexRead::Key(key) => file.index_read(&mut cx, buf, key),
            IndexRead::Last(key) => file.index_read_last(&mut cx, buf, key),
            IndexRead::Next => file.index_next(&mut cx, buf),
            IndexRead::Prev => file.index_prev(&mut cx, buf),
            IndexRead::FirstRow => file.index_first(&mut cx, buf),
            IndexRead::LastRow => file.index_last(&mut cx, buf),
            IndexRead::NextSame(key) => file.index_next_same(&mut cx, buf, key),
        };
        self.psi.end_fetch(wait, idx, read.is_ok() || is_search, thd);
        self.after_read(thd, 0, idx, read)
    }

    /// `ha_index_read_map`
    pub fn ha_index_read(&mut self, thd: &mut Thd, key: KeyRange) -> HaResult<()> {
        self.ha_index(thd, IndexRead::Key(key), None)
    }

    /// `ha_index_read_last_map`
    pub fn ha_index_read_last(&mut self, thd: &mut Thd, key: KeyRange) -> HaResult<()> {
        self.ha_index(thd, IndexRead::Last(key), None)
    }

    pub fn ha_index_next(&mut self, thd: &mut Thd) -> HaResult<()> {
        self.ha_index(thd, IndexRead::Next, None)
    }

    pub fn ha_index_prev(&mut self, thd: &mut Thd) -> HaResult<()> {
        self.ha_index(thd, IndexRead::Prev, None)
    }

    pub fn ha_index_first(&mut self, thd: &mut Thd) -> HaResult<()> {
        self.ha_index(thd, IndexRead::FirstRow, None)
    }

    pub fn ha_index_last(&mut self, thd: &mut Thd) -> HaResult<()> {
        self.ha_index(thd, IndexRead::LastRow, None)
    }

    pub fn ha_index_next_same(&mut self, thd: &mut Thd, key: &[u8]) -> HaResult<()> {
        self.ha_index(thd, IndexRead::NextSame(key), None)
    }

    /// `ft_init_ext_with_hints`
    pub fn ft_init_ext_with_hints(
        &mut self,
        thd: &mut Thd,
        inx: u32,
        key: &strings::SqlString,
        hints: &FtHints,
    ) -> Result<Box<dyn FtInfo>, Reported> {
        let (file, mut cx, _) = self.parts(thd);
        file.ft_init_ext_with_hints(&mut cx, inx, key.as_bytes(), key.charset(), hints)
    }

    /// `ft_init`
    pub fn ft_init(&mut self, thd: &mut Thd) -> HaResult<()> {
        let (file, mut cx, _) = self.parts(thd);
        file.ft_init(&mut cx)
    }

    /// `ha_ft_read`
    pub fn ha_ft_read(&mut self, thd: &mut Thd, ft: &mut dyn FtInfo) -> HaResult<()> {
        let (file, mut cx, records) = self.parts(thd);
        let read = file.ft_read(&mut cx, ft, &mut records[0]);
        self.after_read(thd, 0, MAX_KEY, read)
    }

    /// `ha_index_read_idx_map`: a row of any index into `record[record]`, without `ha_index_init`.
    pub fn ha_index_read_idx(&mut self, thd: &mut Thd, record: usize, idx: u32, key: KeyRange) -> HaResult<()> {
        let (file, mut cx, records) = self.parts(thd);
        let read = file.index_read_idx(&mut cx, &mut records[record], idx, key);
        self.after_read(thd, record, idx, read)
    }

    /// `ha_read_first_row`
    pub fn ha_read_first_row(&mut self, thd: &mut Thd, primary_key: u32) -> HaResult<()> {
        thd.shared.status.ha_read_first_count.add(1);
        let ordered = |t: &Table| t.file.index_flags(&t.share, primary_key, 0, false) & HA_READ_ORDER != 0;
        // Many deleted rows at the start would be passed one by one.
        if self.file.stats().deleted < 10 || primary_key >= MAX_KEY || !ordered(self) {
            self.ha_rnd_init(thd, true)?;
            let read = loop {
                match self.ha_rnd_next(thd) {
                    Err(HaError::RECORD_DELETED) => {}
                    read => break read,
                }
            };
            read.and(self.ha_rnd_end())
        } else {
            self.ha_index_init(thd, primary_key, false)?;
            let read = self.ha_index_first(thd);
            read.and(self.ha_index_end())
        }
    }

    /// `set_end_range`: where the scan of the active index is to end; `None` at its end.
    pub fn set_end_range(&mut self, range: Option<&KeyRange>, descending: bool) {
        self.state.end_range = range.map(|range| EndRange {
            key: range.key.to_vec(),
            keypart_map: range.keypart_map,
            on_equal: match range.flag {
                RkeyFunction::ReadBeforeKey => Some(Ordering::Greater),
                RkeyFunction::ReadAfterKey => Some(Ordering::Less),
                _ => None,
            },
            descending,
        });
    }

    /// `compare_key(end_range)`: whether the current row is behind the end of the range.
    fn is_behind_range(&self, sql_mode: session::SqlMode) -> bool {
        let Some(range) = self.state.end_range.as_ref() else {
            return false;
        };
        let index = &self.share.keys[self.state.active_index as usize];
        // The engine has compared, or the array of a multi-valued index is not in the row.
        if self.state.in_range_check_pushed_down || (index.flags & HA_MULTI_VALUED_KEY != 0 && self.key_read) {
            return false;
        }
        range.compare(sql_mode, &self.record[0], &self.share, index) == Ordering::Greater
    }

    /// `ha_read_range_first`: the first row of a range of the active index. `KEY_NOT_FOUND` becomes `END_OF_FILE`.
    pub fn ha_read_range_first(
        &mut self,
        thd: &mut Thd,
        start_key: Option<KeyRange>,
        end_key: Option<KeyRange>,
        eq_range: bool,
        cond: Option<&mut IndexCondition>,
    ) -> HaResult<()> {
        self.state.eq_range = eq_range;
        self.set_end_range(end_key.as_ref(), false);
        let how = start_key.map_or(IndexRead::FirstRow, IndexRead::Key);
        self.ha_index(thd, how, cond).map_err(|e| match e {
            HaError::KEY_NOT_FOUND => HaError::END_OF_FILE,
            e => e,
        })?;
        self.end_if_behind_range(thd)
    }

    fn end_if_behind_range(&mut self, thd: &Thd) -> HaResult<()> {
        if self.is_behind_range(thd.variables.sql_mode) {
            self.file.unlock_row();
            self.status = STATUS_NOT_FOUND;
            return Err(HaError::END_OF_FILE);
        }
        Ok(())
    }

    /// `ha_read_range_next`
    pub fn ha_read_range_next(&mut self, thd: &mut Thd, cond: Option<&mut IndexCondition>) -> HaResult<()> {
        if !self.state.eq_range {
            self.ha_index(thd, IndexRead::Next, cond)?;
            return self.end_if_behind_range(thd);
        }
        let range = self.state.end_range.take().expect("a range of one value has an end");
        let read = self.ha_index(thd, IndexRead::NextSame(&range.key), cond);
        self.state.end_range = Some(range);
        read
    }

    /// `ha_records`: the number of rows, counted if the engine does not know it. An error that ends the transaction is reported.
    pub fn ha_records(&mut self, thd: &mut Thd) -> HaResult<u64> {
        if self.state.cached_table_flags & HA_COUNT_ROWS_INSTANT != 0 {
            return Ok(self.file.stats().records);
        }
        let (file, mut cx, records) = self.parts(thd);
        let counted = file.records(&mut cx, &mut records[0]);
        if let Err(
            e @ (HaError::LOCK_DEADLOCK
            | HaError::LOCK_TABLE_FULL
            | HaError::LOCK_WAIT_TIMEOUT
            | HaError::QUERY_INTERRUPTED),
        ) = counted
        {
            let _ = self.print_error(thd, e);
        }
        counted
    }

    /// `records_in_range`
    pub fn records_in_range(&mut self, thd: &mut Thd, idx: u32, min: Option<KeyRange>, max: Option<KeyRange>) -> u64 {
        let (file, mut cx, _) = self.parts(thd);
        file.records_in_range(&mut cx, idx, min, max)
    }

    pub fn info(&mut self, thd: &mut Thd, flag: u32) -> HaResult<()> {
        let (file, mut cx, _) = self.parts(thd);
        file.info(&mut cx, flag)
    }

    fn mark_trx_read_write(&mut self, thd: &mut Thd) {
        if !self.state.trx_read_write && self.share.tmp_table == TmpTableType::NoTmpTable {
            self.state.trx_read_write = true;
            mark_trx_read_write(thd, &self.share.db_type);
        }
    }

    /// Writes `record[0]`.
    pub fn ha_write_row(&mut self, thd: &mut Thd) -> HaResult<()> {
        self.mark_trx_read_write(thd);
        let wait = self.psi.start(TableIo::Write, MAX_KEY);
        let (file, mut cx, record) = self.parts(thd);
        let result = file.write_row(&mut cx, &mut record[0]);
        self.psi.end(wait, TableIo::Write, MAX_KEY);
        result?;
        self.binlog_log_row(thd, None, Some(0))
    }

    /// `binlog_log_row`: the binary log hears of the change.
    #[inline]
    fn binlog_log_row(&self, thd: &mut Thd, before: Option<usize>, after: Option<usize>) -> HaResult<()> {
        if self.no_replicate {
            return Ok(());
        }
        match BINLOG_LOG_ROW.get() {
            Some(log) => log(thd, self, before, after).map_err(|_| HaError::RBR_LOGGING_FAILED),
            None => Ok(()),
        }
    }

    /// `record[1]` is the old row, `record[0]` the new one.
    pub fn ha_update_row(&mut self, thd: &mut Thd) -> HaResult<()> {
        self.mark_trx_read_write(thd);
        let wait = self.psi.start(TableIo::Update, self.state.active_index);
        let (file, mut cx, [new, old]) = self.parts(thd);
        let result = file.update_row(&mut cx, old, new);
        self.psi.end(wait, TableIo::Update, self.state.active_index);
        result?;
        self.binlog_log_row(thd, Some(1), Some(0))
    }

    /// Deletes the current row, which is `record[record]`.
    pub fn ha_delete_row(&mut self, thd: &mut Thd, record: usize) -> HaResult<()> {
        self.mark_trx_read_write(thd);
        let wait = self.psi.start(TableIo::Delete, self.state.active_index);
        let (file, mut cx, records) = self.parts(thd);
        let result = file.delete_row(&mut cx, &records[record]);
        self.psi.end(wait, TableIo::Delete, self.state.active_index);
        result?;
        self.binlog_log_row(thd, Some(record), None)
    }

    pub fn ha_delete_all_rows(&mut self, thd: &mut Thd) -> HaResult<()> {
        self.mark_trx_read_write(thd);
        let (file, mut cx, _) = self.parts(thd);
        file.delete_all_rows(&mut cx)
    }

    pub fn ha_start_bulk_insert(&mut self, rows: u64) {
        self.state.estimation_rows_to_insert = rows;
        self.file.start_bulk_insert(rows);
    }

    pub fn ha_end_bulk_insert(&mut self, thd: &mut Thd) -> HaResult<()> {
        self.state.estimation_rows_to_insert = 0;
        let (file, mut cx, _) = self.parts(thd);
        file.end_bulk_insert(&mut cx)
    }

    pub fn ha_external_lock(&mut self, thd: &mut Thd, lock: ExternalLock) -> HaResult<()> {
        if lock == ExternalLock::Unlock {
            self.close_clones(thd);
        }
        thd.shared.status.ha_external_lock_count.add(1);
        let (file, mut cx, _) = self.parts(thd);
        file.external_lock(&mut cx, lock)?;
        self.state.lock_type = lock;
        self.state.trx_read_write = false;
        self.state.cached_table_flags = self.file.table_flags(thd);
        Ok(())
    }

    /// `start_stmt`: a statement begins with a table that LOCK TABLES has locked.
    pub fn ha_start_stmt(&mut self, thd: &mut Thd, lock_type: ThrLockType) -> HaResult<()> {
        self.state.trx_read_write = false;
        let (file, mut cx, _) = self.parts(thd);
        file.start_stmt(&mut cx, lock_type)
    }

    pub fn ha_check(&mut self, thd: &mut Thd, flags: u32) -> HaAdmin {
        let (file, mut cx, _) = self.parts(thd);
        file.check(&mut cx, flags)
    }

    pub fn ha_repair(&mut self, thd: &mut Thd, flags: u32) -> HaAdmin {
        let (file, mut cx, _) = self.parts(thd);
        file.repair(&mut cx, flags)
    }

    /// `ha_enable_indexes`, `ha_disable_indexes`
    pub fn ha_switch_indexes(&mut self, thd: &mut Thd, mode: KeySwitch, enable: bool) -> HaResult<()> {
        let (file, mut cx, _) = self.parts(thd);
        if enable {
            file.enable_indexes(&mut cx, mode)
        } else {
            file.disable_indexes(mode)
        }
    }

    /// `ha_reset`: the statement is over.
    pub fn ha_reset(&mut self) -> HaResult<()> {
        self.psi.flush();
        let _ = self.file.extra(HaExtra::NoIgnoreDupKey);
        let _ = self.file.extra(HaExtra::WriteCannotReplace);
        self.file.cancel_pushed_idx_cond();
        self.state.in_range_check_pushed_down = false;
        self.file.reset()
    }

    /// `restore_auto_increment`: a row was not written; the next one takes its number.
    pub fn restore_auto_increment(&mut self, prev_insert_id: u64) {
        self.state.next_insert_id = if prev_insert_id > 0 {
            prev_insert_id
        } else {
            self.state.insert_id_for_cur_row
        };
    }

    /// `ha_release_auto_increment`: the numbers that the statement has not used are given back.
    pub fn ha_release_auto_increment(&mut self) {
        self.file.release_auto_increment();
        let state = &mut self.state;
        state.insert_id_for_cur_row = 0;
        state.auto_inc_interval_for_cur_row = DiscreteInterval::default();
        state.auto_inc_intervals_count = 0;
        state.next_insert_id = 0;
    }
}

impl EndRange {
    /// The key of a row with the end, in the order of the index: `compare_key`, `compare_key_in_buffer`. An engine that ends the scan
    /// itself or has a pushed condition (`compare_key_icp`) turns it round where the scan goes down.
    pub fn compare(&self, sql_mode: session::SqlMode, row: &Record, share: &TableShare, index: &Key) -> Ordering {
        let order = key_cmp(sql_mode, row, &share.fields, &index.key_part, &self.key, false);
        match self.on_equal {
            Some(on_equal) if order == Ordering::Equal => on_equal,
            _ => order,
        }
    }
}

const AUTO_INC_DEFAULT_NB_MAX_BITS: u32 = 16;
const AUTO_INC_DEFAULT_NB_MAX: u64 = (1 << AUTO_INC_DEFAULT_NB_MAX_BITS) - 1;

/// `compute_next_insert_id`: the first value after `nr` that `auto_increment_increment` and `auto_increment_offset` allow.
pub fn compute_next_insert_id(nr: u64, increment: u64, offset: u64) -> u64 {
    let next = if increment == 1 {
        nr.wrapping_add(1)
    } else {
        (nr.wrapping_add(increment).wrapping_sub(offset) / increment)
            .wrapping_mul(increment)
            .wrapping_add(offset)
    };
    if next <= nr { u64::MAX } else { next }
}

/// `prev_insert_id`: the last value up to `nr` that they allow.
fn prev_insert_id(nr: u64, increment: u64, offset: u64) -> u64 {
    if nr < offset || increment == 1 {
        return nr;
    }
    (nr - offset) / increment * increment + offset
}

impl HaContext<'_> {
    /// `ha_statistic_increment`
    pub fn status(&self) -> &session::status_vars::SessionStatus {
        &self.thd.shared.status
    }

    /// `update_auto_increment`: gives the AUTO_INCREMENT column of a new row its value, unless it has one.
    pub fn update_auto_increment<H: Handler + ?Sized>(&mut self, file: &mut H, row: &mut Record) -> HaResult<()> {
        let field_index = self.next_number_field.expect("the statement asks for it");
        let field = &self.share.fields[field_index as usize];
        let variables = &self.thd.variables;
        let (increment, offset) = (variables.auto_increment_increment, variables.auto_increment_offset);
        let zero_counts = self.autoinc_is_explicit && variables.sql_mode & MODE_NO_AUTO_VALUE_ON_ZERO != 0;
        let is_error = |thd: &mut Thd, code| thd.da().error().is_some_and(|e| e.mysql_errno == code);
        let value = field.val_int(self.thd, row).unwrap_or(0) as u64;
        if value != 0 || zero_counts {
            if is_error(self.thd, errors::ER_TRUNCATED_WRONG_VALUE) {
                return Err(HaError::AUTOINC_ERANGE);
            }
            let next = self.state.next_insert_id;
            if (field.is_unsigned() || value as i64 > 0) && next > 0 && value >= next {
                self.state.next_insert_id = compute_next_insert_id(value, increment, offset);
            }
            self.state.insert_id_for_cur_row = 0;
            return Ok(());
        }
        let mut nr = self.state.next_insert_id;
        if nr > field.get_max_int_value() {
            return Err(HaError::AUTOINC_READ_FAILED);
        }
        let mut reserved = None;
        if nr >= self.state.auto_inc_interval_for_cur_row.maximum {
            let count = self.state.auto_inc_intervals_count;
            let estimation = self.state.estimation_rows_to_insert;
            let values;
            // `SET insert_id`: once.
            let forced = std::mem::take(&mut self.thd.forced_insert_id);
            if forced != 0 {
                (nr, values) = (forced, if estimation > 0 { estimation } else { u64::MAX });
            } else {
                let desired = match () {
                    () if count == 0 && estimation > 0 => estimation,
                    () if count == 0 && self.state.bulk_insert_row_cnt > 0 => self.state.bulk_insert_row_cnt,
                    // Twice as many each time.
                    () if count <= AUTO_INC_DEFAULT_NB_MAX_BITS => (1 << count).min(AUTO_INC_DEFAULT_NB_MAX),
                    () => AUTO_INC_DEFAULT_NB_MAX,
                };
                (nr, values) = file.get_auto_increment(self, row, offset, increment, desired);
                if nr == u64::MAX {
                    return Err(HaError::AUTOINC_READ_FAILED);
                }
                nr = compute_next_insert_id(nr.wrapping_sub(1), increment, offset);
            }
            // With other columns before it in the key each value depends on them.
            if self.share.next_number_keypart == 0 {
                reserved = Some(values);
            }
        }
        if nr == u64::MAX {
            return Err(HaError::AUTOINC_ERANGE);
        }
        if field.store_int(self.thd, row, nr as i64, true) != TypeConversionStatus::Ok {
            if is_error(self.thd, errors::ER_WARN_DATA_OUT_OF_RANGE) {
                return Err(HaError::AUTOINC_ERANGE);
            }
            // The largest value that the column has.
            nr = prev_insert_id(field.val_int(self.thd, row).unwrap_or(0) as u64, increment, offset);
            if field.store_int(self.thd, row, nr as i64, true) != TypeConversionStatus::Ok {
                nr = field.val_int(self.thd, row).unwrap_or(0) as u64;
            }
        }
        if let Some(values) = reserved {
            self.state.auto_inc_interval_for_cur_row = DiscreteInterval {
                minimum: nr,
                maximum: if values == u64::MAX {
                    values
                } else {
                    nr.wrapping_add(values.wrapping_mul(increment))
                },
            };
            self.state.auto_inc_intervals_count += 1;
        }
        self.state.insert_id_for_cur_row = nr;
        self.state.next_insert_id = compute_next_insert_id(nr, increment, offset);
        Ok(())
    }

    /// `handler::get_auto_increment`: one more than the greatest value in the index, of the rows with the same columns before it.
    pub fn get_auto_increment_by_index<H: Handler + ?Sized>(&mut self, file: &mut H, row: &Record) -> (u64, u64) {
        let idx = self.share.next_number_index;
        let index = &self.share.keys[idx as usize];
        let keypart = self.share.next_number_keypart;
        let mut read_set = self.read_set.clone();
        for part in index.user_parts() {
            read_set.set(part.field_index.into());
        }
        let share = self.share;
        let mut last = share.new_record();
        let mut cx = HaContext {
            thd: &mut *self.thd,
            share,
            read_set: &read_set,
            write_set: self.write_set,
            key_read: true,
            state: &mut *self.state,
            next_number_field: None,
            autoinc_is_explicit: false,
            index_cond: None,
            part_info: None,
        };
        let _ = file.extra(HaExtra::Keyread);
        let active = std::mem::replace(&mut cx.state.active_index, idx);
        let found = file.index_init(&mut cx, idx, true).map(|()| {
            if keypart == 0 {
                return (file.index_last(&mut cx, &mut last), u64::MAX);
            }
            let mut key = [0; MAX_KEY_LENGTH as usize];
            key_copy(&mut key, row, &share.fields, index, share.next_number_key_offset);
            let range = index.range(&key, make_prev_keypart_map(keypart), RkeyFunction::ReadPrefixLast);
            (file.index_read(&mut cx, &mut last, range), 1)
        });
        let _ = file.index_end();
        cx.state.active_index = active;
        let _ = file.extra(HaExtra::NoKeyread);
        let field = &share.fields[share.found_next_number_field.expect("an AUTO_INCREMENT column") as usize];
        match found {
            Err(_) => (u64::MAX, 0),
            Ok((Ok(()), n)) => (field.val_int(cx.thd, &last).map_or(u64::MAX, |v| v as u64 + 1), n),
            Ok((Err(HaError::END_OF_FILE | HaError::KEY_NOT_FOUND), n)) => (1, n),
            Ok((Err(_), n)) => (u64::MAX, n),
        }
    }
}

/// `is_index_access_error`: an error other than that there is no row.
pub fn is_index_access_error(error: HaError) -> bool {
    !matches!(error, HaError::END_OF_FILE | HaError::KEY_NOT_FOUND)
}

/// `handler::is_ignorable_error`: one that INSERT IGNORE goes on after.
pub fn is_ignorable_error(error: HaError) -> bool {
    matches!(
        error,
        HaError::FOUND_DUPP_KEY | HaError::FOUND_DUPP_UNIQUE | HaError::ROW_IS_REFERENCED | HaError::NO_REFERENCED_ROW
    )
}

/// `handler::is_fatal_error`
pub fn is_fatal_error(error: HaError) -> bool {
    !is_ignorable_error(error)
        && !matches!(
            error,
            HaError::LOCK_WAIT_TIMEOUT | HaError::LOCK_DEADLOCK | HaError::NULL_IN_SPATIAL
        )
}

impl Table {
    /// `get_dup_key`: the number of the key that the error is about.
    pub fn get_dup_key(&mut self, thd: &mut Thd, error: HaError) -> Option<u32> {
        if matches!(
            error,
            HaError::FOUND_DUPP_KEY | HaError::FOUND_DUPP_UNIQUE | HaError::NULL_IN_SPATIAL | HaError::DROP_INDEX_FK
        ) {
            let _ = self.info(thd, HA_STATUS_ERRKEY | HA_STATUS_NO_LOCK);
            return self.file.errkey();
        }
        None
    }

    /// `print_keydup_error`: "Duplicate entry 'x' for key 't.k'" about `record[0]`; `key` is `None` if the engine does not know it.
    pub fn print_keydup_error(&self, thd: &mut Thd, key: Option<&Key>, table_name: Option<&str>) -> Reported {
        let mut value = key.map_or(Vec::new(), |key| {
            key_unpack(thd, &self.record[0], &self.share.fields, key)
        });
        let text = errors::text_in(errors::ER_DUP_ENTRY_WITH_KEY_NAME, thd.message_language);
        let max_length = session::MYSQL_ERRMSG_SIZE - text.len();
        if value.len() >= max_length {
            value.truncate(max_length - 4);
            value.extend(b"...");
        }
        let table_name = table_name.unwrap_or(&self.share.table_name);
        let key_name = key.map_or("*UNKNOWN*".to_owned(), |key| format!("{table_name}.{}", key.name));
        thd.my_message(
            errors::ER_DUP_ENTRY,
            errors::format(text, &[(&value).into(), (&key_name).into()]),
        )
    }

    /// `print_lock_error`: what `external_lock` has refused.
    pub fn print_lock_error(&mut self, thd: &mut Thd, error: HaError) -> Reported {
        use errors::*;
        let code = match error {
            HaError::LOCK_WAIT_TIMEOUT => ER_LOCK_WAIT_TIMEOUT,
            HaError::READ_ONLY_TRANSACTION => ER_READ_ONLY_TRANSACTION,
            HaError::LOCK_DEADLOCK => ER_LOCK_DEADLOCK,
            HaError::WRONG_COMMAND => return thd.my_error(ER_ILLEGAL_HA, &[self.file.table_type().into()]),
            _ => return thd.my_error(ER_CANT_LOCK, &[error.0.into(), (&error.text()).into()]),
        };
        thd.my_error(code, &[])
    }

    /// `handler::print_error`: reports an error of the engine.
    pub fn print_error(&mut self, thd: &mut Thd, error: HaError) -> Reported {
        use errors::*;
        let share = self.share.clone();
        let name = || Arg::from(&share.table_name);
        let db_and_name = [Arg::from(&share.db), name()];
        if error == HaError::NO_PARTITION_FOUND
            && let Some(part_info) = self.part_info.as_deref()
        {
            return part_info.print_no_partition_found(thd);
        }
        let code = match error {
            HaError(libc::EACCES) => ER_OPEN_AS_READONLY,
            HaError(libc::EAGAIN) => ER_FILE_USED,
            HaError(libc::ENOENT) => {
                return thd.my_error(ER_FILE_NOT_FOUND, &[name(), error.0.into(), (&error.text()).into()]);
            }
            HaError::KEY_NOT_FOUND | HaError::NO_ACTIVE_RECORD | HaError::RECORD_DELETED | HaError::END_OF_FILE => {
                ER_KEY_NOT_FOUND
            }
            HaError::WRONG_MRG_TABLE_DEF => ER_WRONG_MRG_TABLE,
            HaError::FOUND_DUPP_KEY => match self.get_dup_key(thd, error) {
                Some(key) => return self.print_keydup_error(thd, share.keys.get(key as usize), None),
                None => ER_DUP_KEY,
            },
            HaError::FOREIGN_DUPLICATE_KEY => {
                let value = key_unpack(thd, &self.record[0], &share.fields, &share.keys[0]);
                return match self.file.get_foreign_dup_key() {
                    Some((table, key)) => thd.my_error(
                        ER_FOREIGN_DUPLICATE_KEY_WITH_CHILD_INFO,
                        &[name(), (&value).into(), (&table).into(), (&key).into()],
                    ),
                    None => thd.my_error(ER_FOREIGN_DUPLICATE_KEY_WITHOUT_CHILD_INFO, &[name(), (&value).into()]),
                };
            }
            HaError::NULL_IN_SPATIAL => return thd.my_error(ER_CANT_CREATE_GEOMETRY_OBJECT, &[]),
            HaError::FOUND_DUPP_UNIQUE => ER_DUP_UNIQUE,
            HaError::RECORD_CHANGED => ER_CHECKREAD,
            HaError::CRASHED => ER_NOT_KEYFILE,
            HaError::WRONG_IN_RECORD | HaError::CRASHED_ON_USAGE => ER_CRASHED_ON_USAGE,
            HaError::CRASHED_ON_REPAIR => ER_CRASHED_ON_REPAIR,
            HaError::OUT_OF_MEM => ER_OUT_OF_RESOURCES,
            HaError::SE_OUT_OF_MEMORY => {
                return thd.my_error(ER_ENGINE_OUT_OF_MEMORY, &[self.file.table_type().into()]);
            }
            HaError::WRONG_COMMAND | HaError::WRONG_CREATE_OPTION => ER_ILLEGAL_HA,
            HaError::OLD_FILE => ER_OLD_KEYFILE,
            HaError::UNSUPPORTED => ER_UNSUPPORTED_EXTENSION,
            HaError::RECORD_FILE_FULL | HaError::INDEX_FILE_FULL => {
                log_err!(ERROR_LEVEL, ER_SERVER_RECORD_FILE_FULL, &share.table_name);
                ER_RECORD_FILE_FULL
            }
            HaError::DISK_FULL_NOWAIT => {
                log_err!(ERROR_LEVEL, ER_SERVER_DISK_FULL_NOWAIT, &share.table_name);
                ER_DISK_FULL_NOWAIT
            }
            HaError::LOCK_WAIT_TIMEOUT => ER_LOCK_WAIT_TIMEOUT,
            HaError::LOCK_TABLE_FULL => ER_LOCK_TABLE_FULL,
            HaError::LOCK_DEADLOCK => ER_LOCK_DEADLOCK,
            HaError::READ_ONLY_TRANSACTION => ER_READ_ONLY_TRANSACTION,
            HaError::CANNOT_ADD_FOREIGN => ER_CANNOT_ADD_FOREIGN,
            HaError::ROW_IS_REFERENCED | HaError::NO_REFERENCED_ROW => {
                let mut text = b" (".to_vec();
                text.extend(self.file.get_error_message(error).unwrap_or_default().0);
                text.push(b')');
                let code = if error == HaError::ROW_IS_REFERENCED {
                    ER_ROW_IS_REFERENCED_2
                } else {
                    ER_NO_REFERENCED_ROW_2
                };
                return thd.my_error(code, &[(&text).into()]);
            }
            HaError::TABLE_DEF_CHANGED => ER_TABLE_DEF_CHANGED,
            HaError::NO_SUCH_TABLE => return thd.my_error(ER_NO_SUCH_TABLE, &db_and_name),
            HaError::RBR_LOGGING_FAILED => ER_BINLOG_ROW_LOGGING_FAILED,
            HaError::DROP_INDEX_FK => {
                let key = self.get_dup_key(thd, error);
                let key = key.and_then(|key| share.keys.get(key as usize));
                return thd.my_error(ER_DROP_INDEX_FK, &[key.map_or("???", |key| &key.name).into()]);
            }
            HaError::TABLE_NEEDS_UPGRADE => ER_TABLE_NEEDS_UPGRADE,
            HaError::NO_PARTITION_FOUND => ER_WRONG_PARTITION_NAME,
            HaError::TABLE_READONLY => ER_OPEN_AS_READONLY,
            HaError::AUTOINC_READ_FAILED => ER_AUTOINC_READ_FAILED,
            HaError::AUTOINC_ERANGE => ER_WARN_DATA_OUT_OF_RANGE,
            HaError::TOO_MANY_CONCURRENT_TRXS => ER_TOO_MANY_CONCURRENT_TRXS,
            HaError::INDEX_COL_TOO_LONG => ER_INDEX_COLUMN_TOO_LONG,
            HaError::NOT_IN_LOCK_PARTITIONS => ER_ROW_DOES_NOT_MATCH_GIVEN_PARTITION_SET,
            HaError::INDEX_CORRUPT => ER_INDEX_CORRUPT,
            HaError::UNDO_REC_TOO_BIG => ER_UNDO_RECORD_TOO_BIG,
            HaError::TABLE_IN_FK_CHECK => ER_TABLE_IN_FK_CHECK,
            HaError::MISSING_CREATE_OPTION => {
                return thd.my_error(ER_MISSING_HA_CREATE_OPTION, &[self.file.table_type().into()]);
            }
            HaError::TOO_MANY_FIELDS => ER_TOO_MANY_FIELDS,
            HaError::INNODB_READ_ONLY => ER_INNODB_READ_ONLY,
            HaError::TEMP_FILE_WRITE_FAILURE => ER_TEMP_FILE_WRITE_FAILURE,
            HaError::INNODB_FORCED_RECOVERY => ER_INNODB_FORCED_RECOVERY,
            HaError::TABLE_CORRUPT => return thd.my_error(ER_TABLE_CORRUPT, &db_and_name),
            HaError::QUERY_INTERRUPTED => ER_QUERY_INTERRUPTED,
            HaError::TABLESPACE_MISSING => {
                let table = format!("`{}`.`{}`", share.db, share.table_name);
                return thd.my_error(ER_TABLESPACE_MISSING, &[(&table).into()]);
            }
            HaError::TABLESPACE_IS_NOT_EMPTY => return thd.my_error(ER_TABLESPACE_IS_NOT_EMPTY, &db_and_name),
            HaError::WRONG_FILE_NAME => ER_WRONG_FILE_NAME,
            HaError::NOT_ALLOWED_COMMAND => ER_NOT_ALLOWED_COMMAND,
            HaError::NO_SESSION_TEMP => ER_NO_SESSION_TEMP,
            HaError::WRONG_TABLE_NAME => ER_WRONG_TABLE_NAME,
            HaError::TOO_LONG_PATH => ER_TABLE_NAME_CAUSES_TOO_LONG_PATH,
            _ => {
                if error != HaError::TOO_BIG_ROW
                    && let Some((text, temporary)) = self.file.get_error_message(error)
                {
                    let code = if temporary {
                        ER_GET_TEMPORARY_ERRMSG
                    } else {
                        ER_GET_ERRMSG
                    };
                    let args = [error.0.into(), (&text).into(), self.file.table_type().into()];
                    return thd.my_error(code, &args);
                }
                return thd.my_error(ER_GET_ERRNO, &[error.0.into(), (&error.text()).into()]);
            }
        };
        thd.my_error(code, &[name(), error.0.into()])
    }
}

/// Estimates that the costs of a plan are made of.
impl Table {
    /// `index_only_read_time`: reads of a page for `records` entries of an index.
    pub fn index_only_read_time(&self, idx: u32, records: f64) -> f64 {
        let entry = self.share.keys[idx as usize].key_length + self.file.ref_length();
        let keys_per_block = 1 + (self.file.stats().block_size / 2) / entry;
        (records + keys_per_block as f64 - 1.0) / keys_per_block as f64
    }

    /// `table_in_memory_estimate`
    pub fn table_in_memory_estimate(&self) -> f64 {
        let stats = self.file.stats();
        let known = stats.table_in_mem_estimate;
        known.unwrap_or_else(|| self.estimate_in_memory_buffer(stats.data_file_length))
    }

    /// `index_in_memory_estimate`
    pub fn index_in_memory_estimate(&self, idx: u32) -> f64 {
        let stats = self.file.stats();
        if let Some(&estimate) = stats.index_in_mem_estimate.get(idx as usize) {
            return estimate;
        }
        let clustered = idx == self.share.primary_key && self.file.primary_key_is_clustered();
        self.estimate_in_memory_buffer(if clustered {
            stats.data_file_length
        } else {
            stats.index_file_length
        })
    }

    /// `estimate_in_memory_buffer`: all of what is less than a fifth of the buffer, nothing of what is larger than it.
    fn estimate_in_memory_buffer(&self, size: u64) -> f64 {
        let buffer = self.file.get_memory_buffer_size().filter(|&n| n > 0);
        let share = size as f64 / buffer.unwrap_or(100 << 20) as f64;
        const LIMIT: f64 = 0.2;
        if share < LIMIT {
            1.0
        } else if share > 1.0 {
            0.0
        } else {
            1.0 - (share - LIMIT) / (1.0 - LIMIT)
        }
    }
}
