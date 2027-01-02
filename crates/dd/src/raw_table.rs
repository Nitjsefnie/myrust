// Copyright (c) 2014, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/dd/impl/raw/raw_record.cc, raw_table.cc, raw_record_set.cc, sql/dd/impl/transaction_impl.cc.

//! Rows of the dictionary's tables. An object has one description of its row (`fn(&mut Object, &mut Exchange)`), which goes through the
//! columns in their order and serves both directions: it writes the row from the object, or the object from the row.

use crate::object_id::INVALID_OBJECT_ID;
use crate::properties::Properties;
use crate::types::ExpressionText;
use errors::HaError;
use handler::*;
use session::{Reported, Thd};
use strings::{SqlString, my_charset_bin, my_charset_utf8mb3_general_ci as system_charset_info};

/// An enumeration of the dictionary: 0 stands for NULL in the tables.
pub trait DdEnum: Copy {
    fn number(self) -> u64;
    fn of_number(n: u64) -> Option<Self>;
}

/// Whole numbers in a column
pub trait DdNumber: Copy {
    fn to(self) -> i64;
    fn of(n: i64) -> Self;
}

macro_rules! numbers {
    ($($t:ty),*) => { $(impl DdNumber for $t {
        fn to(self) -> i64 {
            self as i64
        }
        fn of(n: i64) -> Self {
            n as $t
        }
    })* };
}
numbers!(u32, u64, i64);

/// One row on its way.
pub struct Exchange<'a> {
    thd: &'a mut Thd,
    table: &'a mut Table,
    /// The row is written.
    store: bool,
    at: usize,
    failed: Result<(), Reported>,
    /// A number or a text that the dictionary does not know.
    invalid: bool,
}

impl Exchange<'_> {
    /// The next column, which has to have this name.
    fn field(&mut self, name: &str) -> usize {
        let n = self.at;
        debug_assert_eq!(self.table.share.fields[n].field_name, name);
        self.at += 1;
        n
    }

    fn note(&mut self, result: Result<(), Reported>) {
        if self.failed.is_ok() {
            self.failed = result;
        }
    }

    /// A value that does not fit whole into its column
    fn note_status(&mut self, status: TypeConversionStatus) {
        use TypeConversionStatus::*;
        self.invalid |= !matches!(status, Ok | NoteTimeTruncated | NoteTruncated);
    }

    fn set_null(&mut self, n: usize) {
        let share = &self.table.share;
        share.fields[n].set_null(self.thd, &mut self.table.record[0]);
    }

    fn is_null(&self, n: usize) -> bool {
        self.table.share.fields[n].is_null(&self.table.record[0])
    }

    fn put_int(&mut self, n: usize, value: i64) {
        let f = &self.table.share.fields[n];
        f.set_notnull(&mut self.table.record[0]);
        let status = f.store_int(self.thd, &mut self.table.record[0], value, true);
        self.note_status(status);
    }

    fn get_int(&mut self, n: usize) -> i64 {
        let value = self.table.share.fields[n].val_int(self.thd, &self.table.record[0]);
        match value {
            Ok(value) => value,
            Err(e) => {
                self.note(Err(e));
                0
            }
        }
    }

    fn put_bytes(&mut self, n: usize, value: &[u8], binary: bool) {
        let f = &self.table.share.fields[n];
        f.set_notnull(&mut self.table.record[0]);
        let charset = if binary { my_charset_bin } else { system_charset_info };
        let status = f.store_str(self.thd, &mut self.table.record[0], value, charset);
        self.note_status(status);
    }

    fn get_bytes(&mut self, n: usize) -> Vec<u8> {
        if self.is_null(n) {
            return Vec::new();
        }
        let mut buf = SqlString::default();
        let value = self.table.share.fields[n].val_str(self.thd, &self.table.record[0], &mut buf);
        match value.map(<[u8]>::to_vec) {
            Ok(value) => value,
            Err(e) => {
                self.note(Err(e));
                Vec::new()
            }
        }
    }

    /// The number of the object, which AUTO_INCREMENT gives where it has none.
    pub fn id(&mut self, name: &str, value: &mut u64) {
        let n = self.field(name);
        if !self.store {
            *value = self.get_int(n) as u64;
        } else if *value == INVALID_OBJECT_ID {
            self.put_int(n, 0);
        } else {
            self.put_int(n, *value as i64);
        }
    }

    /// `store_ref_id`: NULL for no object
    pub fn ref_id(&mut self, name: &str, value: &mut u64) {
        let n = self.field(name);
        match self.store {
            true if *value == INVALID_OBJECT_ID => self.set_null(n),
            true => self.put_int(n, *value as i64),
            false if self.is_null(n) => *value = INVALID_OBJECT_ID,
            false => *value = self.get_int(n) as u64,
        }
    }

    pub fn number<T: DdNumber>(&mut self, name: &str, value: &mut T) {
        let n = self.field(name);
        if self.store {
            self.put_int(n, value.to());
        } else {
            *value = T::of(if self.is_null(n) { 0 } else { self.get_int(n) });
        }
    }

    pub fn opt_number<T: DdNumber + Default>(&mut self, name: &str, value: &mut T, is_null: &mut bool) {
        let n = self.field(name);
        match self.store {
            true if *is_null => self.set_null(n),
            true => self.put_int(n, value.to()),
            false => {
                *is_null = self.is_null(n);
                *value = if *is_null { T::default() } else { T::of(self.get_int(n)) };
            }
        }
    }

    pub fn flag(&mut self, name: &str, value: &mut bool) {
        let mut n = u32::from(*value);
        self.number(name, &mut n);
        *value = n != 0;
    }

    pub fn enumeration<E: DdEnum>(&mut self, name: &str, value: &mut E) {
        let mut n = value.number();
        self.opt_number(name, &mut n, &mut (value.number() == 0));
        match E::of_number(n) {
            Some(e) => *value = e,
            None => self.invalid = true,
        }
    }

    /// A text, `NULL` where `is_null`
    pub fn opt_text(&mut self, name: &str, value: &mut String, is_null: &mut bool) {
        let n = self.field(name);
        match self.store {
            true if *is_null => self.set_null(n),
            true => self.put_bytes(n, value.as_bytes(), false),
            false => {
                *is_null = self.is_null(n);
                match String::from_utf8(self.get_bytes(n)) {
                    Ok(text) => *value = text,
                    Err(_) => self.invalid = true,
                }
            }
        }
    }

    pub fn text(&mut self, name: &str, value: &mut String) {
        self.opt_text(name, value, &mut false);
    }

    /// NULL for an empty text
    pub fn text_or_null(&mut self, name: &str, value: &mut String) {
        let mut is_null = value.is_empty();
        self.opt_text(name, value, &mut is_null);
    }

    pub fn opt_bytes(&mut self, name: &str, value: &mut Vec<u8>, is_null: &mut bool) {
        let n = self.field(name);
        match self.store {
            true if *is_null => self.set_null(n),
            true => self.put_bytes(n, value, true),
            false => {
                *is_null = self.is_null(n);
                *value = self.get_bytes(n);
            }
        }
    }

    pub fn bytes(&mut self, name: &str, value: &mut Vec<u8>) {
        self.opt_bytes(name, value, &mut false);
    }

    /// NULL for an empty text
    pub fn expression_or_null(&mut self, name: &str, value: &mut ExpressionText) {
        let mut is_null = value.is_empty();
        self.opt_bytes(name, &mut value.0, &mut is_null);
    }

    /// NULL for none
    pub fn properties(&mut self, name: &str, value: &mut Properties) {
        let mut text = value.raw_string();
        self.text_or_null(name, &mut text);
        if !self.store {
            match Properties::parse(&text) {
                Some(p) => *value = p,
                None => self.invalid = true,
            }
        }
    }

    /// `user@host`
    pub fn definer(&mut self, name: &str, user: &mut String, host: &mut String) {
        let mut text = format!("{user}@{host}");
        self.text(name, &mut text);
        if !self.store {
            let (u, h) = text.rsplit_once('@').unwrap_or((&text, ""));
            (*user, *host) = (u.into(), h.into());
        }
    }

    /// `store_timestamp`: microseconds since 1970
    pub fn timestamp(&mut self, name: &str, value: &mut u64) {
        let n = self.field(name);
        let f = &self.table.share.fields[n];
        if self.store {
            let datetime = crate::utils::microseconds_to_datetime(*value);
            f.set_notnull(&mut self.table.record[0]);
            let status = f.store_datetime(self.thd, &mut self.table.record[0], &datetime, 6);
            self.note_status(status);
        } else {
            match f.val_datetime(self.thd, &self.table.record[0], Default::default()) {
                Ok(datetime) => *value = datetime.map_or(0, |d| crate::utils::datetime_to_microseconds(&d)),
                Err(e) => self.note(Err(e)),
            }
        }
    }

    /// Columns that nobody asks for
    pub fn skip(&mut self, columns: usize) {
        debug_assert!(!self.store);
        self.at += columns;
    }

    /// Goes to a column by its name.
    pub fn seek(&mut self, name: &str) {
        debug_assert!(!self.store);
        let fields = &self.table.share.fields;
        self.at = (fields.iter().position(|f| f.field_name == name)).expect("the dictionary has this column");
    }

    pub fn rest(&mut self) {
        self.skip(self.table.share.fields.len() - self.at);
    }

    /// A column that this object has nothing for
    pub fn nothing(&mut self, name: &str) {
        let n = self.field(name);
        if self.store {
            self.set_null(n);
        }
    }
}

/// `Open_dictionary_tables_ctx`: the tables that are open for reading or writing, by a session of their own.
pub struct OpenTables<'a> {
    pub thd: &'a mut Thd,
    pub tables: Vec<Option<Box<Table>>>,
    pub lock: ExternalLock,
    /// `Table_ref::…`: opens the table with a number in `TABLES`.
    pub open: &'a dyn Fn(&mut Thd, usize) -> Result<Box<Table>, Reported>,
}

/// The description of a row
pub type Columns<'f> = &'f mut dyn FnMut(&mut Exchange);

impl OpenTables<'_> {
    fn number(name: &str) -> usize {
        let found = crate::tables::TABLES.iter().position(|t| t.name == name);
        found.expect("a table of the dictionary")
    }

    fn table(&mut self, name: &str) -> Result<(&mut Thd, &mut Box<Table>), Reported> {
        let n = Self::number(name);
        if self.tables[n].is_none() {
            let mut table = (self.open)(self.thd, n)?;
            table.use_all_columns();
            let lock_type = if self.lock == ExternalLock::Write {
                ThrLockType::Write
            } else {
                ThrLockType::Read
            };
            table.file.store_lock(self.thd, lock_type);
            if let Err(e) = table.ha_external_lock(self.thd, self.lock) {
                return Err(table.print_lock_error(self.thd, e));
            }
            self.tables[n] = Some(table);
        }
        Ok((self.thd, self.tables[n].as_mut().expect("just opened")))
    }

    fn exchange(&mut self, name: &str, store: bool, columns: Columns) -> Result<(), Reported> {
        let (thd, table) = self.table(name)?;
        let mut x = Exchange {
            thd,
            table,
            store,
            at: 0,
            failed: Ok(()),
            invalid: false,
        };
        columns(&mut x);
        debug_assert_eq!(x.at, x.table.share.fields.len(), "{name}");
        let (failed, invalid) = (x.failed, x.invalid);
        failed?;
        if invalid {
            return Err(thd.my_error(errors::ER_INVALID_DD_OBJECT, &[name.into(), "Invalid value".into()]));
        }
        Ok(())
    }

    /// `Raw_new_record::insert`. Gives the number that the row got.
    pub fn insert(&mut self, name: &str, columns: Columns) -> Result<u64, Reported> {
        let (_, table) = self.table(name)?;
        table.restore_default_values();
        self.exchange(name, true, columns)?;
        let (thd, table) = self.table(name)?;
        table.next_number_field = table.share.found_next_number_field;
        table.autoinc_field_has_explicit_non_null_value.set(false);
        table.state.insert_id_for_cur_row = 0;
        if let Err(e) = table.ha_write_row(thd) {
            return Err(table.print_error(thd, e));
        }
        Ok(table.state.insert_id_for_cur_row)
    }

    /// The rows that begin with this number in the first index that has `column` first.
    fn each(
        &mut self,
        name: &str,
        column: &str,
        id: u64,
        f: &mut dyn FnMut(&mut Self) -> Result<(), Reported>,
    ) -> Result<(), Reported> {
        let (thd, table) = self.table(name)?;
        let share = table.share.clone();
        let first = |k: &Key| share.fields[usize::from(k.key_part[0].field_index)].field_name == column;
        let index = share
            .keys
            .iter()
            .position(first)
            .expect("each table has an index for it");
        let key = id.to_le_bytes();
        let wanted = &key[..share.keys[index].key_part[0].store_length as usize];
        let range = KeyRange {
            key: wanted,
            keypart_map: 1,
            flag: RkeyFunction::ReadKeyExact,
        };
        let begun = table.ha_index_init(thd, index as u32, true);
        let mut read = begun.and_then(|()| table.ha_index_read(thd, range));
        let mut result = Ok(());
        while read.is_ok() && result.is_ok() {
            result = f(self);
            let (thd, table) = self.table(name)?;
            read = table.ha_index_next_same(thd, wanted);
        }
        let (thd, table) = self.table(name)?;
        let _ = table.ha_index_end();
        result?;
        match read {
            Err(HaError::KEY_NOT_FOUND | HaError::END_OF_FILE) | Ok(()) => Ok(()),
            Err(e) => Err(table.print_error(thd, e)),
        }
    }

    /// `restore_items`: the parts of an object, in the order of the index
    pub fn read<T: Default>(
        &mut self,
        name: &str,
        column: &str,
        id: u64,
        columns: fn(&mut T, &mut Exchange),
    ) -> Result<Vec<T>, Reported> {
        let mut found = Vec::new();
        self.each(name, column, id, &mut |s| {
            let mut item = T::default();
            s.exchange(name, false, &mut |x| columns(&mut item, x))?;
            found.push(item);
            Ok(())
        })?;
        Ok(found)
    }

    /// `drop_items`
    pub fn delete(&mut self, name: &str, column: &str, id: u64) -> Result<(), Reported> {
        self.each(name, column, id, &mut |s| {
            let (thd, table) = s.table(name)?;
            table.ha_delete_row(thd, 0).map_err(|e| table.print_error(thd, e))
        })
    }

    /// All rows of a table
    pub fn scan<T: Default>(&mut self, name: &str, columns: fn(&mut T, &mut Exchange)) -> Result<Vec<T>, Reported> {
        let (thd, table) = self.table(name)?;
        let mut read = table.ha_rnd_init(thd, true).and_then(|()| table.ha_rnd_next(thd));
        let mut found = Vec::new();
        while read.is_ok() {
            let mut item = T::default();
            self.exchange(name, false, &mut |x| columns(&mut item, x))?;
            found.push(item);
            let (thd, table) = self.table(name)?;
            read = table.ha_rnd_next(thd);
        }
        let (thd, table) = self.table(name)?;
        let _ = table.ha_rnd_end();
        match read {
            Err(HaError::END_OF_FILE) | Ok(()) => Ok(found),
            Err(e) => Err(table.print_error(thd, e)),
        }
    }

    /// Changes the one row of a table (`dd_properties`), or makes it.
    pub fn replace_all(&mut self, name: &str, columns: Columns) -> Result<(), Reported> {
        let (thd, table) = self.table(name)?;
        let first = table.ha_rnd_init(thd, true).and_then(|()| table.ha_rnd_next(thd));
        let result = match first {
            Err(HaError::END_OF_FILE) => self.insert(name, columns).map(|_| ()),
            Err(e) => Err(table.print_error(thd, e)),
            Ok(()) => {
                table.store_record();
                self.exchange(name, true, columns)?;
                let (thd, table) = self.table(name)?;
                match table.ha_update_row(thd) {
                    Ok(()) | Err(HaError::RECORD_IS_THE_SAME) => Ok(()),
                    Err(e) => Err(table.print_error(thd, e)),
                }
            }
        };
        let _ = self.table(name)?.1.ha_rnd_end();
        result
    }

    /// Commits or, after an error, rolls back, and closes the tables. With `prepares` the transaction is to be committed later.
    pub fn end<T>(mut self, result: Result<T, Reported>, prepares: bool) -> Result<T, Reported> {
        let ended = match &result {
            Ok(_) => ha_commit_low(self.thd, false).and_then(|()| match prepares {
                true => ha_prepare_low(self.thd, true),
                false => ha_commit_low(self.thd, true),
            }),
            Err(_) => ha_rollback_low(self.thd, false).and_then(|()| ha_rollback_low(self.thd, true)),
        };
        for table in self.tables.iter_mut().flatten() {
            let _ = table.ha_external_lock(self.thd, ExternalLock::Unlock);
            let _ = table.close();
        }
        result.and_then(|value| ended.map(|()| value))
    }
}
