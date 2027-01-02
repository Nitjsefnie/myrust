//! Sorted tables against `filesort.tsv`: what MySQL 9.7.4 answered to `tools/filesort_cases.py`, the way it took and the order of rows with
//! the same key included.

#[path = "../../handler/tests/common/mod.rs"]
mod common;

use common::table_of;
use errors::HaError;
use filesort::*;
use handler::*;
use session::{CheckFields, Reported, Thd};
use std::sync::Arc;
use strings::{SqlString, my_charset_utf8mb4_0900_ai_ci};

/// `VALUES` of the script.
fn values_of(sql_type: &str) -> Vec<String> {
    let text = include_str!("../../../tools/filesort_cases.py");
    let values = text.split_once(&format!("\"{sql_type}\": \"")).unwrap().1;
    let mut values = values.split_once('\n').unwrap().0.to_owned();
    // The strings that are written as a sum.
    values = values.replace(
        "\" + \"x\" * 90 + \" \" + \"ä\" * 60",
        &format!("{} {}\"", "x".repeat(90), "ä".repeat(60)),
    );
    values
        .split_once('"')
        .unwrap()
        .0
        .split(' ')
        .map(str::to_owned)
        .collect()
}

struct Source<'a> {
    thd: &'a mut Thd,
    table: &'a mut Table,
    keys: Vec<u32>,
    positions: bool,
}

impl SortTables for Source<'_> {
    fn table_count(&self) -> usize {
        1
    }
    fn table(&self, _: usize) -> &Table {
        self.table
    }
    fn table_mut(&mut self, _: usize) -> &mut Table {
        self.table
    }
}

impl SortSource for Source<'_> {
    fn thd(&mut self) -> &mut Thd {
        self.thd
    }

    fn read(&mut self) -> Result<bool, Reported> {
        match self.table.ha_rnd_next(self.thd) {
            Ok(()) => {
                if self.positions {
                    self.table.position();
                }
                Ok(true)
            }
            Err(HaError::END_OF_FILE) => Ok(false),
            Err(e) => panic!("{e:?}"),
        }
    }

    fn value(&mut self, number: usize, key: &SortField, text: &mut SqlString) -> Result<SortValue, Reported> {
        let (thd, row) = (&mut *self.thd, &self.table.record[0]);
        let field = &self.table.share.fields[self.keys[number] as usize];
        if field.is_null(row) {
            return Ok(SortValue::Null);
        }
        Ok(match key.result_type {
            ItemResult::Real => SortValue::Real(field.val_real(thd, row)?),
            ItemResult::Decimal => SortValue::Decimal(field.val_decimal(thd, row)?),
            ItemResult::String => {
                field.val_str_into(thd, row, text)?;
                SortValue::Str
            }
            _ => SortValue::Int(match field.field_type() {
                FieldType::Time => field.val_time(thd, row)?.unwrap().for_comparison(),
                FieldType::Date => field.val_date(thd, row, 0)?.unwrap().for_comparison().into(),
                t if t.is_temporal_with_date() => field.val_date_temporal(thd, row, true),
                _ => field.val_int(thd, row)?,
            }),
        })
    }
}

/// The column as an item of ORDER BY.
fn sort_field(field: &Field, reverse: bool) -> SortField {
    let numbered = matches!(field.real_type(), FieldType::Enum | FieldType::Set) || field.field_type().is_temporal();
    SortField {
        result_type: if numbered { ItemResult::Int } else { field.result_type() },
        field_type: field.field_type(),
        max_length: field.field_length,
        decimals: field.dec,
        is_unsigned: field.is_unsigned(),
        charset: field.charset,
        max_char_length: field.char_length(),
        maybe_null: field.is_nullable(),
        reverse,
        ..SortField::default()
    }
}

fn make_table(thd: &mut Thd, count: usize, seed: u32, types: &[&str]) -> Table {
    let engine: Arc<dyn Handlerton> = Arc::new(heap::HeapHton);
    let columns: Vec<&str> = ["int not null"].iter().chain(types).copied().chain(["int"]).collect();
    let mut share = table_of(thd, engine.clone(), RowType::Default, &columns, &[]);
    share.normalized_path = format!("./core/{seed}");
    let share = Arc::new(share);
    let made = engine.create_table(thd, &share.normalized_path, &share, &HaCreateInfo::default(), &mut ());
    assert_eq!(made, Ok(()));
    let mut table = Table::open(thd, share.clone(), 0).unwrap();
    let values: Vec<Vec<String>> = types.iter().map(|t| values_of(t)).collect();
    let mut state = seed;
    for row in 0..count {
        table.restore_default_values();
        let _ = share.fields[0].store_int(thd, &mut table.record[0], row as i64, false);
        for (field, values) in share.fields[1..].iter().zip(&values) {
            state = state.wrapping_mul(1_103_515_245).wrapping_add(12345);
            let value = &values[(state >> 16) as usize % values.len()];
            if value != "NULL" {
                field.set_notnull(&mut table.record[0]);
                let _ = field.store_str(
                    thd,
                    &mut table.record[0],
                    value.as_bytes(),
                    my_charset_utf8mb4_0900_ai_ci,
                );
            }
        }
        table.ha_write_row(thd).unwrap();
    }
    table
}

/// Runs the sort of a line and writes the line again from `key_size` on.
fn sort(thd: &mut Thd, table: &mut Table, rows_in_table: u64, words: &[&str]) -> Vec<String> {
    let [_, kind, memory, max_sort_length, limit, read, keys, estimate, ..] = words else {
        panic!("{words:?}")
    };
    thd.variables.sort_buffer_size = memory.parse().unwrap();
    thd.variables.max_sort_length = max_sort_length.parse().unwrap();
    let limit = limit.parse().unwrap_or(HA_POS_ERROR);
    table.read_set_internal.clear_all();
    read.split(',')
        .for_each(|c| table.read_set_internal.set(c[1..].parse().unwrap()));
    let number = |key: &str| key[1..].trim_end_matches('-').parse::<u32>().unwrap();
    let share = table.share.clone();
    let sortorder = keys.split(',');
    let sortorder = sortorder.map(|k| sort_field(&share.fields[number(k) as usize], k.ends_with('-')));
    let is_update = *kind == "U";
    let mut sort = Filesort::new(sortorder.collect(), limit, false, is_update);
    let counters = |thd: &Thd| {
        let status = &thd.shared.status;
        [
            status.filesort_merge_passes.get(),
            status.filesort_rows.get(),
            session::status_vars::GLOBAL_STATUS.my_tmp_file_created.get(),
        ]
    };
    let before = counters(thd);
    table.ha_rnd_init(thd, true).unwrap();
    let mut source = Source {
        positions: is_update,
        keys: keys.split(',').map(number).collect(),
        thd,
        table,
    };
    // The trace has 15 where it is less.
    let estimate = match estimate.parse().unwrap() {
        15 => rows_in_table.min(15),
        n => n,
    };
    let (result, found_rows) = sort.sort(&mut source, estimate).unwrap();
    let after = counters(source.thd);
    source.table.ha_rnd_end().unwrap();
    // Reading does not find the row in the record by chance.
    source.table.record[0].buf.fill(0xa5);
    let mut rows = SortedRows::new(result);
    let Source { thd, table, .. } = source;
    let mut tables = OneTable(table);
    let mut ids = Vec::new();
    for _ in 0..2 {
        ids.clear();
        rows.init(thd, &mut tables, Some(&sort)).unwrap();
        while rows.read(thd, &mut tables, Some(&sort)).unwrap() {
            let share = tables.0.share.clone();
            ids.push(share.fields[0].val_int(thd, &tables.0.record[0]).unwrap());
        }
    }
    rows.end(&mut tables);
    assert!(found_rows >= ids.len() as u64);
    let (param, summary) = (&sort.param, &sort.summary);
    let key = if param.using_varlen_keys() {
        "varlen_sort_key"
    } else {
        "fixed_sort_key"
    };
    let rest = match () {
        () if param.using_packed_addons() => "packed_additional_fields",
        () if param.using_addon_fields() => "additional_fields",
        () => "rowid",
    };
    let unpacked = if param.using_packed_addons() {
        ""
    } else {
        param.addon_fields_status.text()
    };
    let order = ids.iter().fold(1, |n, id| (n * 31 + id) % 1_000_000_007);
    let first: Vec<_> = ids.iter().take(40).map(i64::to_string).collect();
    vec![
        summary.num_rows_estimate.to_string(),
        param.max_compare_length().to_string(),
        param.max_record_length().to_string(),
        param.max_rows_per_buffer.to_string(),
        summary.num_initial_chunks.to_string(),
        summary.peak_memory_used.to_string(),
        summary.sort_algorithm.text().to_owned(),
        unpacked.to_owned(),
        format!("<{key}, {rest}>"),
        summary.no_priority_queue.unwrap_or("chosen").to_owned(),
        (after[0] - before[0]).to_string(),
        (after[1] - before[1]).to_string(),
        (after[2] - before[2]).to_string(),
        order.to_string(),
        first.join(","),
    ]
}

/// The rows of a sort of all rows that leaves out those with the key of another, and how many different keys there are.
fn sort_distinct(thd: &mut Thd, table: &mut Table, words: &[&str]) -> [Vec<Record>; 2] {
    let [_, _, memory, max_sort_length, _, _, keys, ..] = words else {
        panic!("{words:?}")
    };
    thd.variables.sort_buffer_size = memory.parse().unwrap();
    thd.variables.max_sort_length = max_sort_length.parse().unwrap();
    let share = table.share.clone();
    let number = |key: &str| key[1..].trim_end_matches('-').parse::<u32>().unwrap();
    let keys: Vec<(u32, bool)> = keys.split(',').map(|k| (number(k), k.ends_with('-'))).collect();
    [false, true].map(|remove_duplicates| {
        let sortorder = keys
            .iter()
            .map(|&(i, reverse)| sort_field(&share.fields[i as usize], reverse));
        let mut sort = Filesort::new(sortorder.collect(), HA_POS_ERROR, remove_duplicates, false);
        table.ha_rnd_init(thd, true).unwrap();
        let mut source = Source {
            positions: false,
            keys: keys.iter().map(|k| k.0).collect(),
            thd,
            table,
        };
        let (result, _) = sort.sort(&mut source, 1000).unwrap();
        table.ha_rnd_end().unwrap();
        let mut rows = SortedRows::new(result);
        let mut found: Vec<Record> = Vec::new();
        let mut tables = OneTable(table);
        rows.init(thd, &mut tables, Some(&sort)).unwrap();
        while rows.read(thd, &mut tables, Some(&sort)).unwrap() {
            let row = &tables.0.record[0];
            let same = |field: &Field, a: &Record| match (field.is_null(a), field.is_null(row)) {
                (false, false) => field.cmp(0, a, row).is_eq(),
                (a, b) => a == b,
            };
            let is_like_last = |last: &Record| keys.iter().all(|k| same(&share.fields[k.0 as usize], last));
            if remove_duplicates || !found.last().is_some_and(is_like_last) {
                found.push(row.clone());
            }
        }
        rows.end(&mut tables);
        found
    })
}

struct OneTable<'a>(&'a mut Table);

impl SortTables for OneTable<'_> {
    fn table_count(&self) -> usize {
        1
    }
    fn table(&self, _: usize) -> &Table {
        self.0
    }
    fn table_mut(&mut self, _: usize) -> &mut Table {
        self.0
    }
}

#[test]
fn rows_come_as_from_mysql() {
    let thd = &mut Thd::new(1);
    thd.variables.time_zone = Some(session::Str::Static("+01:00"));
    thd.variables.sql_mode = 0;
    thd.variables.max_heap_table_size = 100_000_000;
    thd.check_for_truncated_fields = CheckFields::Warn;
    let (mut count, mut wrong, mut table, mut what, mut rows_in_table) = (0, Vec::new(), None, "", 0);
    for line in include_str!("filesort.tsv").lines() {
        let words: Vec<&str> = line.split('\t').collect();
        if let ["T", count, seed, types @ ..] = &words[..] {
            table = Some(make_table(thd, count.parse().unwrap(), seed.parse().unwrap(), types));
            what = line;
            rows_in_table = count.parse().unwrap();
            continue;
        }
        count += 1;
        let mut ours = sort(thd, table.as_mut().unwrap(), rows_in_table, &words);
        let mut expected = words[7..].to_vec();
        if words[1] == "U" && words[16] == "chosen" {
            // In the queue positions are compared too, and here they are addresses.
            expected.truncate(13);
            ours.truncate(13);
        }
        // Keys that are cut at `max_sort_length` are not the values.
        if words[1] == "F" && words[3] == "1024" {
            let [expected, ours] = sort_distinct(thd, table.as_mut().unwrap(), &words);
            assert_eq!(expected.len(), ours.len(), "{what} {}", words[6]);
        }
        if ours != expected {
            wrong.push(format!(
                "{what}\n  {}\n    MySQL {}\n    ours  {}",
                words[..7].join(" "),
                expected.join(" | "),
                ours.join(" | ")
            ));
        }
    }
    let shown: Vec<_> = wrong.iter().step_by(wrong.len().div_ceil(12).max(1)).cloned().collect();
    assert!(
        wrong.is_empty(),
        "{} of {count} differ:\n{}",
        wrong.len(),
        shown.join("\n")
    );
}
