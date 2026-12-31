//! The engine TempTable: its memory against `temptable.tsv`, what MySQL 9.7.4 answered to `tools/temptable_cases.py`; its rows and indexes against a
//! model; and temporary tables of the server in it and on their way to disk.

#[path = "../../handler/tests/common/mod.rs"]
mod common;

use common::table_of;
use errors::HaError;
use handler::*;
use session::Thd;
use std::collections::BTreeMap;
use std::sync::Arc;
use strings::my_charset_utf8mb4_0900_ai_ci;
use temptable::TemptableHton;

/// Stands for InnoDB: this engine once more, without its limit.
#[derive(Debug)]
struct Disk;

impl Handlerton for Disk {
    fn name(&self) -> &'static str {
        "InnoDB"
    }
    fn comment(&self) -> &'static str {
        ""
    }
    fn db_type(&self) -> u8 {
        DB_TYPE_INNODB
    }
    fn create_handler(&self, partitioned: bool) -> Box<dyn Handler> {
        TemptableHton.create_handler(partitioned)
    }
    fn create_table(
        &self,
        thd: &mut Thd,
        name: &str,
        share: &Arc<TableShare>,
        info: &HaCreateInfo,
        dd: &mut dyn std::any::Any,
    ) -> HaResult<()> {
        let size = std::mem::replace(&mut thd.variables.tmp_table_size, u64::MAX);
        let created = TemptableHton.create_table(thd, name, share, info, dd);
        thd.variables.tmp_table_size = size;
        created
    }
    fn delete_table(&self, thd: &mut Thd, name: &str, dd: &dyn std::any::Any) -> HaResult<()> {
        TemptableHton.delete_table(thd, name, dd)
    }
    fn rename_table(
        &self,
        _: &mut Thd,
        _: &str,
        _: &str,
        _: &dyn std::any::Any,
        _: &mut dyn std::any::Any,
    ) -> HaResult<()> {
        Err(HaError::WRONG_COMMAND)
    }
}

fn install_engines() {
    ha_install_engine(Arc::new(heap::HeapHton));
    ha_install_engine(Arc::new(TemptableHton));
    ha_install_engine(Arc::new(Disk));
}

fn session() -> Thd {
    let mut thd = Thd::new(1);
    thd.variables.sql_mode = 0;
    thd
}

/// `value` of the script.
fn store_value(thd: &mut Thd, field: &Field, row: &mut Record, number: usize, column: usize) {
    if field.is_nullable() && number % 5 == 4 {
        let _ = field.reset(row);
        return field.set_null(thd, row);
    }
    field.set_notnull(row);
    let limit = match field.kind {
        FieldKind::Varstring { .. } => field.field_length / field.charset.mbmaxlen + 1,
        FieldKind::Blob { .. } => 900,
        _ => {
            let _ = field.store_int(thd, row, number as i64, false);
            return;
        }
    };
    let text = "x".repeat((number * 7 + column) % limit as usize);
    let _ = field.store_str(thd, row, text.as_bytes(), my_charset_utf8mb4_0900_ai_ci);
}

/// The temporary table of a case, to be filled.
fn group_table(thd: &mut Thd, kind: &str, types: &[&str]) -> (Table, usize) {
    let types: Vec<&str> = std::iter::once("int not null").chain(types.iter().copied()).collect();
    let share = Arc::new(table_of(thd, Arc::new(TemptableHton), RowType::Default, &types, &[]));
    let mut columns: Vec<TmpColumn> = share
        .fields
        .iter()
        .map(|field| TmpColumn {
            field: create_tmp_field_from_field(field, &field.field_name, false),
            default_field: None,
        })
        .collect();
    let group_columns = if kind == "D" { columns.len() } else { 1 };
    let group: Vec<TmpGroupItem> = (0..group_columns)
        .map(|i| TmpGroupItem {
            column: i as u16,
            max_char_length: share.fields[i].field_length / share.fields[i].charset.mbmaxlen,
            is_non_deterministic: false,
        })
        .collect();
    let group_length = share.fields[..group_columns]
        .iter()
        .map(|f| u32::from(f.is_nullable()) + if f.is_blob() { 16_777_216 } else { f.pack_length() + 1 });
    if kind == "G" {
        let definition = FieldDefinition {
            field_type: FieldType::Longlong,
            field_length: 21,
            ..FieldDefinition::default()
        };
        let mut field = make_field(&definition, FieldPlace::default()).unwrap();
        field.flags |= NOT_NULL_FLAG;
        columns.push(TmpColumn {
            field,
            default_field: None,
        });
    }
    let count = share.fields.len();
    let param = TmpTableParam {
        columns,
        group: &group,
        group_length: group_length.sum(),
        ..TmpTableParam::default()
    };
    (create_tmp_table(thd, param).unwrap().0, count)
}

/// Writes rows until one is refused; how many there are then.
fn fill(thd: &mut Thd, table: &mut Table, rows: usize, columns: usize) -> usize {
    let share = table.share.clone();
    if table.hash_field.is_some() {
        table.ha_index_init(thd, 0, false).unwrap();
    }
    for number in 0..rows {
        let _ =
            share.fields[table.hidden_field_count as usize].store_int(thd, &mut table.record[0], number as i64, false);
        for column in 1..columns {
            let field = &share.fields[table.hidden_field_count as usize + column];
            store_value(thd, field, &mut table.record[0], number, column);
        }
        assert!(check_unique_fields(thd, table));
        if let Err(e) = table.ha_write_row(thd) {
            assert_eq!(e, HaError::RECORD_FILE_FULL);
            return number;
        }
    }
    rows
}

#[test]
fn memory_is_counted_as_in_mysql() {
    install_engines();
    let thd = &mut session();
    let mut wrong = Vec::new();
    for line in include_str!("temptable.tsv").lines() {
        let words: Vec<&str> = line.split('\t').collect();
        let [kind, rows, size, types @ ..] = &words[..] else {
            panic!("{line}")
        };
        let (rows, size): (usize, u64) = (rows.parse().unwrap(), size.parse().unwrap());
        let filled = [size, size - 1].map(|limit| {
            thd.variables.tmp_table_size = limit;
            let (mut table, columns) = group_table(thd, kind, types);
            let filled = fill(thd, &mut table, rows, columns);
            close_tmp_table(thd, &mut table);
            filled
        });
        if filled[0] < rows || filled[1] == rows {
            wrong.push(format!("{line}: {filled:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

struct Random(u32);

impl Random {
    fn below(&mut self, n: u32) -> u32 {
        self.0 = self.0.wrapping_mul(1_103_515_245).wrapping_add(12345);
        (self.0 >> 16) % n
    }
}

/// Row numbers by a key, as the server reads them.
fn by_key(thd: &mut Thd, table: &mut Table, idx: u32, flag: RkeyFunction, values: &[(u16, &str)]) -> Vec<i64> {
    let share = table.share.clone();
    let mut probe = share.new_record();
    for (column, value) in values {
        let field = &share.fields[*column as usize];
        field.set_notnull(&mut probe);
        let _ = field.store_str(thd, &mut probe, value.as_bytes(), my_charset_utf8mb4_0900_ai_ci);
    }
    let key = &share.keys[idx as usize];
    let mut buf = vec![0; key.key_length as usize];
    key_copy(&mut buf, &probe, &share.fields, key, 0);
    let parts = make_prev_keypart_map(values.len() as u32);
    table.ha_index_init(thd, idx, false).unwrap();
    let range = key.range(&buf, parts, flag);
    let length = range.key.len();
    let mut read = table.ha_index_read(thd, range);
    let mut found = Vec::new();
    while read.is_ok() {
        found.push(share.fields[0].val_int(thd, &table.record[0]).unwrap());
        read = match flag {
            RkeyFunction::ReadKeyExact => table.ha_index_next_same(thd, &buf[..length]),
            RkeyFunction::ReadPrefixLast => table.ha_index_prev(thd),
            _ => table.ha_index_next(thd),
        };
    }
    table.ha_index_end().unwrap();
    found
}

#[test]
fn rows_and_indexes_agree_with_a_model() {
    let thd = &mut session();
    let mut random = Random(3);
    for (case, text) in [
        "varchar(20) character set utf8mb4",
        "char(8) character set latin1",
        "blob",
    ]
    .iter()
    .enumerate()
    {
        let types = ["int not null", "int not null", text, "double"];
        let engine: Arc<dyn Handlerton> = Arc::new(TemptableHton);
        let text_part = if *text == "blob" { "c2(8)" } else { "c2" };
        let keys = [
            "UNIQUE u c0 USING HASH".to_owned(),
            "KEY h c1 USING HASH".to_owned(),
            format!("KEY b c1,{text_part} USING BTREE"),
        ];
        let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
        let mut share = table_of(thd, engine.clone(), RowType::Default, &types, &keys);
        share.normalized_path = format!("model{case}");
        let share = Arc::new(share);
        engine
            .create_table(thd, &share.normalized_path, &share, &HaCreateInfo::default(), &mut ())
            .unwrap();
        let mut table = Table::open(thd, share.clone(), 0).unwrap();
        table.use_all_columns();
        // By the number of the row its values, in the order in which they came.
        let mut model: BTreeMap<i64, (i64, String)> = BTreeMap::new();
        let mut next = 0;
        for step in 0..4000 {
            let chosen = random.below(100);
            if chosen < 55 {
                let is_duplicate = next > 0 && random.below(20) == 0 && model.contains_key(&(next - 1));
                let id = if is_duplicate { next - 1 } else { next };
                let (number, value) = (
                    i64::from(random.below(30)),
                    ["a", "b", "cd", "", "zz"][random.below(5) as usize],
                );
                let row = &mut table.record[0];
                let _ = share.fields[0].store_int(thd, row, id, false);
                let _ = share.fields[1].store_int(thd, row, number, false);
                share.fields[2].set_notnull(row);
                let _ = share.fields[2].store_str(thd, row, value.as_bytes(), my_charset_utf8mb4_0900_ai_ci);
                share.fields[3].set_null(thd, row);
                let written = table.ha_write_row(thd);
                if is_duplicate {
                    assert_eq!(written, Err(HaError::FOUND_DUPP_KEY));
                } else {
                    written.unwrap();
                    model.insert(id, (number, value.to_owned()));
                    next += 1;
                }
            } else if chosen < 75 {
                // A scan deletes some rows, and changes the column that is in no index.
                table.ha_rnd_init(thd, true).unwrap();
                let mut left = random.below(4);
                while left > 0 && table.ha_rnd_next(thd).is_ok() {
                    let id = share.fields[0].val_int(thd, &table.record[0]).unwrap();
                    if random.below(10) == 0 {
                        table.ha_delete_row(thd, 0).unwrap();
                        model.remove(&id).unwrap();
                        left -= 1;
                    } else if random.below(10) == 0 {
                        table.store_record();
                        share.fields[3].set_notnull(&mut table.record[0]);
                        let _ = share.fields[3].store_int(thd, &mut table.record[0], id, false);
                        table.ha_update_row(thd).unwrap();
                    }
                }
                table.ha_rnd_end().unwrap();
            } else if chosen < 98 {
                let (number, value) = (
                    random.below(30).to_string(),
                    ["a", "b", "cd", ""][random.below(4) as usize],
                );
                let wanted: i64 = number.parse().unwrap();
                let same = model.iter().filter(|(_, v)| v.0 == wanted).map(|(id, _)| *id);
                let mut expected: Vec<i64> = same.collect();
                // The last comes first.
                expected.reverse();
                assert_eq!(
                    by_key(thd, &mut table, 1, RkeyFunction::ReadKeyExact, &[(1, &number)]),
                    expected,
                    "{step}"
                );
                let mut ordered: Vec<_> = model.iter().map(|(id, v)| (v.0, v.1.clone(), *id)).collect();
                ordered.sort();
                let ids = |rows: &mut dyn Iterator<Item = &(i64, String, i64)>| rows.map(|r| r.2).collect::<Vec<_>>();
                let expected = ids(&mut ordered.iter().filter(|r| r.0 == wanted && r.1 == value));
                let both = [(1, number.as_str()), (2, value)];
                assert_eq!(
                    by_key(thd, &mut table, 2, RkeyFunction::ReadKeyExact, &both),
                    expected,
                    "{step}"
                );
                let expected = ids(&mut ordered.iter().filter(|r| r.0 >= wanted));
                assert_eq!(
                    by_key(thd, &mut table, 2, RkeyFunction::ReadKeyOrNext, &both[..1]),
                    expected,
                    "{step}"
                );
                let mut expected = ids(&mut ordered.iter().filter(|r| r.0 <= wanted));
                expected.reverse();
                if !ordered.iter().any(|r| r.0 == wanted) {
                    expected.clear();
                }
                assert_eq!(
                    by_key(thd, &mut table, 2, RkeyFunction::ReadPrefixLast, &both[..1]),
                    expected,
                    "{step}"
                );
            } else if random.below(10) == 0 {
                table.ha_delete_all_rows(thd).unwrap();
                model.clear();
            }
            table.info(thd, HA_STATUS_VARIABLE).unwrap();
            assert_eq!(table.file.stats().records, model.len() as u64);
        }
        table.ha_rnd_init(thd, true).unwrap();
        let mut ids = Vec::new();
        while table.ha_rnd_next(thd).is_ok() {
            ids.push(share.fields[0].val_int(thd, &table.record[0]).unwrap());
        }
        assert!(ids.iter().eq(model.keys()));
        table.close().unwrap();
        engine.delete_table(thd, &share.normalized_path, &()).unwrap();
    }
}

/// Counts the rows of each group in a temporary table, which gets too large for memory on the way.
#[test]
fn groups_are_counted_on_the_way_to_disk() {
    install_engines();
    let thd = &mut session();
    for (engine, kind, long) in [(0, "G", false), (0, "D", false), (0, "D", true)] {
        thd.variables.internal_tmp_mem_storage_engine = engine;
        thd.variables.max_heap_table_size = 200_000;
        // A text of more than 512 characters is no key: the groups are told apart by a hash number.
        let types = [if long {
            "varchar(600) character set latin1"
        } else {
            "varchar(20) character set latin1"
        }];
        let (mut table, columns) = group_table(thd, kind, &types);
        assert_eq!(table.hash_field.is_some(), long);
        assert_eq!(table.share.db_type.db_type(), DB_TYPE_HEAP);
        table.ha_index_init(thd, 0, false).unwrap();
        let mut converted = false;
        let mut expected = std::collections::BTreeSet::new();
        for number in (0..12_000).map(|n| n * 7919 % 6000) {
            let share = table.share.clone();
            let first = table.hidden_field_count as usize;
            let _ = share.fields[first].store_int(thd, &mut table.record[0], number, false);
            store_value(thd, &share.fields[first + 1], &mut table.record[0], number as usize, 1);
            let is_new = expected.insert(number);
            let is_unknown = check_unique_fields(thd, &mut table);
            let written = if is_unknown {
                table.ha_write_row(thd)
            } else {
                Err(HaError::FOUND_DUPP_KEY)
            };
            match written {
                Ok(()) => assert!(is_new),
                Err(HaError::FOUND_DUPP_KEY) => assert!(!is_new),
                Err(e) => {
                    let is_duplicate = create_ondisk_from_heap(thd, &mut [&mut table], e, true, true).unwrap();
                    assert_eq!(is_duplicate, !is_new);
                    table.ha_index_init(thd, 0, false).unwrap();
                    converted = true;
                }
            }
        }
        assert!(converted);
        assert_eq!(table.share.db_type.db_type(), DB_TYPE_INNODB);
        table.ha_index_end().unwrap();
        table.ha_rnd_init(thd, true).unwrap();
        let mut rows = Vec::new();
        while table.ha_rnd_next(thd).is_ok() {
            let field = &table.share.fields[table.hidden_field_count as usize];
            rows.push(field.val_int(thd, &table.record[0]).unwrap());
        }
        rows.sort_unstable();
        assert!(rows.iter().eq(&expected), "{} {} {columns}", rows.len(), expected.len());
        close_tmp_table(thd, &mut table);
    }
}
