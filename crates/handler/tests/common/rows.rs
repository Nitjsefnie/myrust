//! Random operations on tables of an engine that has no transactions, against what MySQL 9.7.4 answered to `tools/heap_cases.py` or
//! `tools/myisam_cases.py`.

use crate::common::table_of;
use errors::HaError;
use handler::*;
use session::{CheckFields, Reported, Thd};
use std::cmp::Ordering;
use std::sync::Arc;
use strings::{SqlString, my_charset_utf8mb4_0900_ai_ci};

/// A table and the statements that the cases are made of.
pub struct Case {
    pub table: Table,
    /// For the row that a search is made with.
    probe: Record,
}

fn error_of(thd: &mut Thd, _: Reported) -> String {
    let da = thd.da();
    let error = da.error().map(|e| (e.mysql_errno, e.message_text.clone()));
    da.reset_status();
    let (number, text) = error.expect("it is reported");
    format!("{number} {}", String::from_utf8_lossy(&text))
}

/// The answer of a statement: nothing, or its error.
fn answer(thd: &mut Thd, table: &mut Table, result: HaResult<()>) -> String {
    match result {
        Ok(()) => String::new(),
        Err(e) => {
            let reported = table.print_error(thd, e);
            error_of(thd, reported)
        }
    }
}

fn store(thd: &mut Thd, field: &Field, row: &mut Record, value: &str) {
    if value == "NULL" {
        let _ = field.reset(row);
        field.set_null(thd, row);
    } else {
        field.set_notnull(row);
        let _ = field.store_str(thd, row, value.as_bytes(), my_charset_utf8mb4_0900_ai_ci);
    }
}

fn same_value(field: &Field, a: &Record, b: &Record) -> bool {
    match (field.is_null(a), field.is_null(b)) {
        (false, false) => field.cmp(0, a, b) == Ordering::Equal,
        (a, b) => a == b,
    }
}

impl Case {
    /// `path` is where the files go, for an engine that has some; `options` are `HA_OPTION_…`.
    fn new(
        thd: &mut Thd,
        engine: Arc<dyn Handlerton>,
        columns: &[&str],
        keys: &[&str],
        options: u64,
        path: String,
    ) -> Case {
        let mut share = table_of(thd, engine.clone(), RowType::Default, columns, keys);
        share.db_create_options |= options;
        share.db_options_in_use |= options;
        share.normalized_path = path;
        let share = Arc::new(share);
        let info = HaCreateInfo::default();
        let made = engine.create_table(thd, &share.normalized_path, &share, &info, &mut ());
        assert_eq!(made, Ok(()));
        let mut table = Table::open(thd, share.clone(), 0).unwrap();
        table.use_all_columns();
        table.ha_external_lock(thd, ExternalLock::Write).unwrap();
        let probe = share.new_record();
        Case { table, probe }
    }

    fn id(&self, thd: &mut Thd) -> i64 {
        self.table.share.fields[0].val_int(thd, &self.table.record[0]).unwrap()
    }

    /// All rows of a scan by their numbers, as long as `more` says so.
    fn scan(&mut self, thd: &mut Thd, mut more: impl FnMut(&mut Thd, &mut Table, i64) -> bool) {
        self.table.ha_rnd_init(thd, true).unwrap();
        loop {
            match self.table.ha_rnd_next(thd) {
                Ok(()) => {
                    let id = self.id(thd);
                    if !more(thd, &mut self.table, id) {
                        break;
                    }
                }
                Err(HaError::RECORD_DELETED) => {}
                Err(e) => {
                    assert_eq!(e, HaError::END_OF_FILE);
                    break;
                }
            }
        }
        self.table.ha_rnd_end().unwrap();
    }

    fn insert(&mut self, thd: &mut Thd, values: &str) -> String {
        let share = self.table.share.clone();
        self.table.restore_default_values();
        for (field, value) in share.fields.iter().zip(values.split('|')) {
            store(thd, field, &mut self.table.record[0], value);
        }
        self.table.next_number_field = share.found_next_number_field;
        let result = self.table.ha_write_row(thd);
        self.table.ha_release_auto_increment();
        self.table.next_number_field = None;
        answer(thd, &mut self.table, result)
    }

    fn update(&mut self, thd: &mut Thd, row: i64, column: usize, value: &str) -> String {
        let mut result = None;
        self.scan(thd, |thd, table, id| {
            if id == row {
                table.store_record();
                let share = table.share.clone();
                store(thd, &share.fields[column], &mut table.record[0], value);
                // A row that stays as it is is not written (`compare_records`).
                let [new, old] = &table.record;
                let changed = new.buf != old.buf || new.blobs != old.blobs;
                result = Some(if changed { table.ha_update_row(thd) } else { Ok(()) });
            }
            id != row
        });
        answer(thd, &mut self.table, result.expect("the row is there"))
    }

    fn delete(&mut self, thd: &mut Thd, row: i64) -> String {
        let mut result = None;
        self.scan(thd, |thd, table, id| {
            if id == row {
                result = Some(table.ha_delete_row(thd, 0));
            }
            id != row
        });
        answer(thd, &mut self.table, result.expect("the row is there"))
    }

    fn key(&self, name: &str) -> (u32, Key) {
        let keys = &self.table.share.keys;
        let i = keys.iter().position(|k| k.name == name).unwrap();
        (i as u32, keys[i].clone())
    }

    /// The rows with these values in the columns of a key; `delete` deletes them on the way.
    fn by_key(&mut self, thd: &mut Thd, name: &str, values: &str, delete: bool) -> Vec<i64> {
        let share = self.table.share.clone();
        let (idx, key) = self.key(name);
        for (part, value) in key.key_part.iter().zip(values.split('|')) {
            store(thd, &share.fields[part.field_index as usize], &mut self.probe, value);
        }
        let mut buf = vec![0; key.key_length as usize];
        key_copy(&mut buf, &self.probe, &share.fields, &key, 0);
        let mut found = Vec::new();
        self.table.ha_index_init(thd, idx, false).unwrap();
        let range = key.range(
            &buf,
            make_prev_keypart_map(key.key_part.len() as u32),
            RkeyFunction::ReadKeyExact,
        );
        let mut read = self.table.ha_index_read(thd, range);
        while read.is_ok() {
            let mut fields = key.key_part.iter().map(|p| &share.fields[p.field_index as usize]);
            if fields.all(|f| same_value(f, &self.table.record[0], &self.probe)) {
                found.push(self.id(thd));
                if delete {
                    self.table.ha_delete_row(thd, 0).unwrap();
                }
            }
            read = self.table.ha_index_next_same(thd, &buf);
        }
        assert!(!is_index_access_error(read.unwrap_err()));
        self.table.ha_index_end().unwrap();
        found
    }

    /// The two ends of a range of the first column of a key, which holds no NULL.
    fn ends<'a>(key: &Key, buf: &'a [u8], null: &'a [u8], operator: &str) -> [Option<KeyRange<'a>>; 2] {
        let nullable = key.key_part[0].null_bit != 0;
        let of = |flag| Some(key.range(buf, 1, flag));
        let start = nullable.then(|| key.range(null, 1, RkeyFunction::ReadAfterKey));
        match operator {
            ">=" => [of(RkeyFunction::ReadKeyOrNext), None],
            ">" => [of(RkeyFunction::ReadAfterKey), None],
            "<=" => [start, of(RkeyFunction::ReadAfterKey)],
            "<" => [start, of(RkeyFunction::ReadBeforeKey)],
            _ => [None, None],
        }
    }

    fn first_part(&mut self, thd: &mut Thd, key: &Key, value: &str) -> [Vec<u8>; 2] {
        let share = self.table.share.clone();
        let part = &key.key_part[0];
        store(thd, &share.fields[part.field_index as usize], &mut self.probe, value);
        let mut buf = vec![0; key.key_length as usize];
        key_copy(&mut buf, &self.probe, &share.fields, key, part.store_length.into());
        let mut null = vec![0; buf.len()];
        null[0] = 1;
        [buf, null]
    }

    fn range(&mut self, thd: &mut Thd, name: &str, value: &str, operator: &str, descending: bool) -> Vec<i64> {
        let (idx, key) = self.key(name);
        let [buf, null] = self.first_part(thd, &key, value);
        let [start, end] = Self::ends(&key, &buf, &null, operator);
        let mut found = Vec::new();
        let field = self.table.share.fields[key.key_part[0].field_index as usize].clone();
        // The server asks the condition for each row: texts without padding stand in the index with their spaces.
        let holds = |row: &Record, probe: &Record| match operator {
            ">=" => field.cmp(0, row, probe).is_ge(),
            ">" => field.cmp(0, row, probe).is_gt(),
            "<=" => field.cmp(0, row, probe).is_le(),
            "<" => field.cmp(0, row, probe).is_lt(),
            _ => true,
        };
        self.table.ha_index_init(thd, idx, true).unwrap();
        if !descending {
            let mut read = self.table.ha_read_range_first(thd, start, end, false, None);
            while read.is_ok() {
                if holds(&self.table.record[0], &self.probe) {
                    found.push(self.id(thd));
                }
                read = self.table.ha_read_range_next(thd, None);
            }
            assert_eq!(read, Err(HaError::END_OF_FILE));
        } else {
            // From the end, as `ReverseIndexRangeScanIterator` goes.
            let mut read = match end {
                Some(mut end) if end.flag == RkeyFunction::ReadAfterKey => {
                    end.flag = RkeyFunction::ReadPrefixLastOrPrev;
                    self.table.ha_index_read(thd, end)
                }
                Some(end) => self.table.ha_index_read(thd, end),
                None => self.table.ha_index_last(thd),
            };
            let fields = &self.table.share.clone().fields;
            while read.is_ok() {
                let inside = start.is_none_or(|start| {
                    let order = key_cmp(0, &self.table.record[0], fields, &key.key_part, start.key, false);
                    order == Ordering::Greater
                        || (order == Ordering::Equal && start.flag == RkeyFunction::ReadKeyOrNext)
                });
                if !inside {
                    break;
                }
                if holds(&self.table.record[0], &self.probe) {
                    found.push(self.id(thd));
                }
                read = self.table.ha_index_prev(thd);
            }
        }
        self.table.ha_index_end().unwrap();
        found
    }

    /// Rows with the same value in the first column of a key in the order of their numbers: how they come depends on addresses.
    fn sort_equals(&mut self, thd: &mut Thd, name: &str, rows: &[i64]) -> Vec<i64> {
        let (_, key) = self.key(name);
        let field = self.table.share.fields[key.key_part[0].field_index as usize].clone();
        let mut values = std::collections::HashMap::new();
        self.scan(thd, |_, table, id| {
            values.insert(id, table.record[0].clone());
            true
        });
        let mut sorted = Vec::new();
        for group in rows.chunk_by(|a, b| same_value(&field, &values[a], &values[b])) {
            let mut group = group.to_vec();
            group.sort_unstable();
            sorted.extend(group);
        }
        sorted
    }

    fn status(&mut self, thd: &mut Thd) -> String {
        self.table
            .info(thd, HA_STATUS_VARIABLE | HA_STATUS_CONST | HA_STATUS_AUTO)
            .unwrap();
        let stats = self.table.file.stats();
        let numbers = [
            stats.records,
            stats.data_file_length,
            stats.index_file_length,
            stats.delete_length,
            stats.auto_increment_value,
        ];
        numbers.map(|n| n.to_string()).join(" ")
    }

    fn all_values(&mut self, thd: &mut Thd) -> String {
        let mut rows = Vec::new();
        self.scan(thd, |thd, table, _| {
            let mut values = Vec::new();
            for field in &table.share.clone().fields {
                let mut buf = SqlString::default();
                values.push(if field.is_null(&table.record[0]) {
                    "NULL".to_owned()
                } else {
                    field.val_str_into(thd, &table.record[0], &mut buf).unwrap();
                    let mut text = SqlString::default();
                    text.copy_converted(buf.as_bytes(), buf.charset(), my_charset_utf8mb4_0900_ai_ci);
                    String::from_utf8_lossy(text.as_bytes()).into_owned()
                });
            }
            rows.push(values.join("|"));
            true
        });
        rows.join("\t")
    }
}

fn numbers(text: &str) -> Vec<i64> {
    text.split(',')
        .filter(|t| !t.is_empty())
        .map(|t| t.parse().unwrap())
        .collect()
}

/// Runs the cases of a file; `directory` is for the files of the tables. `more` answers what only one engine has: what is expected, and what it is.
pub fn rows_come_as_from_mysql(
    cases: &str,
    engine: Arc<dyn Handlerton>,
    directory: &str,
    mut more: impl FnMut(&mut Thd, &mut Case, &[&str]) -> Option<(String, String)>,
) {
    let thd = &mut Thd::new(1);
    thd.variables.time_zone = Some(session::Str::Static("+01:00"));
    thd.variables.sql_mode = 0;
    thd.check_for_truncated_fields = CheckFields::Warn;
    let mut wrong: Vec<String> = Vec::new();
    let (mut count, mut columns, mut keys, mut options) = (0, Vec::new(), Vec::new(), 0);
    let mut case: Option<Case> = None;
    let mut is_broken = false;
    for line in cases.lines() {
        count += 1;
        thd.da().reset_conditions();
        let words: Vec<&str> = line.split('\t').collect();
        let (expected, ours) = match (&words[..], case.as_mut()) {
            (["C", types @ ..], _) => {
                columns = types.to_vec();
                continue;
            }
            (["K", names @ ..], _) => {
                keys = names.to_vec();
                continue;
            }
            (["O", names], _) => {
                let option = |name| match name {
                    "pack_keys" => HA_OPTION_PACK_KEYS,
                    "checksum" => HA_OPTION_CHECKSUM,
                    _ => 0,
                };
                options = names.split(' ').map(option).sum();
                continue;
            }
            (["H", size], _) => {
                thd.variables.max_heap_table_size = size.parse().unwrap();
                let path = format!("{directory}/{count}");
                case = Some(Case::new(thd, engine.clone(), &columns, &keys, options, path));
                is_broken = false;
                continue;
            }
            _ if is_broken => continue,
            (["I", values, answer], Some(case)) => (answer.to_string(), case.insert(thd, values)),
            (["U", row, column, value, answer], Some(case)) => {
                let (row, column) = (row.parse().unwrap(), column.parse().unwrap());
                (answer.to_string(), case.update(thd, row, column, value))
            }
            (["D", row, answer], Some(case)) => (answer.to_string(), case.delete(thd, row.parse().unwrap())),
            (["X", key, values], Some(case)) => {
                case.by_key(thd, key, values, true);
                continue;
            }
            (["Q", key, values, rows], Some(case)) => {
                let is_tree = case.key(key).1.algorithm == KeyAlgorithm::Btree;
                let (mut rows, mut ours) = (numbers(rows), case.by_key(thd, key, values, false));
                if is_tree {
                    rows.sort_unstable();
                    ours.sort_unstable();
                }
                (format!("{rows:?}"), format!("{ours:?}"))
            }
            (["G", key, value, operator, order, rows], Some(case)) => {
                let ours = case.range(thd, key, value, operator, *order == "DESC");
                let ours = case.sort_equals(thd, key, &ours);
                (
                    format!("{:?}", case.sort_equals(thd, key, &numbers(rows))),
                    format!("{ours:?}"),
                )
            }
            (["P", name, value, operator, rows], Some(case)) => {
                let (idx, key) = case.key(name);
                let [buf, null] = case.first_part(thd, &key, value);
                let [mut start, end] = Case::ends(&key, &buf, &null, operator);
                if let Some(start) = &mut start {
                    start.flag = RkeyFunction::ReadKeyExact;
                }
                let ours = case.table.records_in_range(thd, idx, start, end);
                (rows.to_string(), ours.max(1).to_string())
            }
            (["S", rows], Some(case)) => {
                let mut ours = Vec::new();
                case.scan(thd, |_, _, id| {
                    ours.push(id);
                    true
                });
                (format!("{:?}", numbers(rows)), format!("{ours:?}"))
            }
            (["Z", numbers], Some(case)) => (numbers.to_string(), case.status(thd)),
            (["E"], Some(case)) => {
                case.table.ha_delete_all_rows(thd).unwrap();
                continue;
            }
            (["F", rows @ ..], Some(case)) => (rows.join("\t"), case.all_values(thd)),
            (words, Some(case)) => more(thd, case, words).unwrap_or_else(|| panic!("{line}")),
            _ => panic!("{line}"),
        };
        if ours != expected {
            // What follows on such a table says nothing.
            is_broken = true;
            wrong.push(format!(
                "line {count} {columns:?} {keys:?}\n  {line}\n    MySQL {expected}\n    ours  {ours}"
            ));
        }
    }
    let shown: Vec<_> = wrong.iter().step_by(wrong.len().div_ceil(10).max(1)).cloned().collect();
    assert!(
        wrong.is_empty(),
        "{} of {count} differ:\n{}",
        wrong.len(),
        shown.join("\n")
    );
}
