//! Tables of the engine CSV against `csv.tsv`: what MySQL 9.7.4 answered to `tools/csv_cases.py`, its files byte for byte.

#[path = "../../handler/tests/common/mod.rs"]
mod common;

use common::table_of;
use csv::TinaHton;
use errors::HaError;
use handler::*;
use session::Thd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use strings::{my_charset_bin, my_charset_utf8mb4_0900_ai_ci};

fn bytes_of(hex: &str) -> Vec<u8> {
    let digits = (0..hex.len()).step_by(2);
    digits
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
        .collect()
}

fn store(thd: &mut Thd, field: &Field, row: &mut Record, hex: &str) {
    let is_binary = field.charset == my_charset_bin;
    let cs = if is_binary {
        my_charset_bin
    } else {
        my_charset_utf8mb4_0900_ai_ci
    };
    let _ = field.store_str(thd, row, &bytes_of(hex), cs);
}

/// A directory of its own, gone with the test.
struct Directory(PathBuf);

impl Directory {
    fn new(name: &str) -> Directory {
        let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("csv-{name}"));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Directory(path)
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn make_table(thd: &mut Thd, name: &str, types: &[&str]) -> Table {
    let engine: Arc<dyn Handlerton> = Arc::new(TinaHton);
    let mut share = table_of(thd, engine.clone(), RowType::Default, types, &[]);
    share.normalized_path = name.to_owned();
    let share = Arc::new(share);
    engine
        .create_table(thd, name, &share, &HaCreateInfo::default(), &mut ())
        .unwrap();
    let mut table = Table::open(thd, share, 0).unwrap();
    table.use_all_columns();
    table
}

/// Calls `f` for each row of a scan with its c0.
fn scan(thd: &mut Thd, table: &mut Table, mut f: impl FnMut(&mut Thd, &mut Table, i64)) {
    table.ha_rnd_init(thd, true).unwrap();
    loop {
        match table.ha_rnd_next(thd) {
            Ok(()) => {
                let id = table.share.fields[0].val_int(thd, &table.record[0]).unwrap();
                f(thd, table, id);
            }
            Err(e) => {
                assert_eq!(e, HaError::END_OF_FILE);
                break;
            }
        }
    }
    table.ha_rnd_end().unwrap();
}

#[test]
fn files_are_those_of_mysql() {
    let directory = Directory::new("files");
    let thd = &mut Thd::new(1);
    thd.variables.sql_mode = 0;
    let name = |n: usize| directory.0.join(format!("t{n}")).to_string_lossy().into_owned();
    let mut table = None;
    for (number, line) in include_str!("csv.tsv").lines().enumerate() {
        let words: Vec<&str> = line.split('\t').collect();
        if let ["T", types @ ..] = &words[..] {
            table = Some((make_table(thd, &name(number), types), number));
            continue;
        }
        let (t, made) = table.as_mut().unwrap();
        let share = t.share.clone();
        match &words[..] {
            ["I", values @ ..] => {
                for (field, value) in share.fields.iter().zip(values) {
                    store(thd, field, &mut t.record[0], value);
                }
                t.ha_write_row(thd).unwrap();
            }
            ["U", rest, value] => scan(thd, t, |thd, t, id| {
                if id % 5 == rest.parse::<i64>().unwrap() {
                    t.store_record();
                    store(thd, &share.fields[1], &mut t.record[0], value);
                    if t.record[0].buf != t.record[1].buf || t.record[0].blobs != t.record[1].blobs {
                        t.ha_update_row(thd).unwrap();
                    }
                }
            }),
            ["D", rest] => scan(thd, t, |thd, t, id| {
                if id % 5 == rest.parse::<i64>().unwrap() {
                    t.ha_delete_row(thd, 0).unwrap();
                }
            }),
            ["R", ids] => {
                let mut ours = Vec::new();
                scan(thd, t, |_, _, id| ours.push(id.to_string()));
                assert_eq!(ours.join(","), *ids, "line {}", number + 1);
            }
            ["F", csv, csm] => {
                assert_eq!(t.ha_check(thd, 0), HaAdmin::Ok);
                t.close().unwrap();
                for (extension, expected) in [("CSV", csv), ("CSM", csm)] {
                    let ours = std::fs::read(format!("{}.{extension}", name(*made))).unwrap();
                    assert_eq!(
                        String::from_utf8_lossy(&ours),
                        String::from_utf8_lossy(&bytes_of(expected)),
                        "line {}",
                        number + 1
                    );
                }
            }
            _ => panic!("{line}"),
        }
    }
}

/// A line that cannot be read makes the table a crashed one; REPAIR keeps the rows before it.
#[test]
fn a_broken_file_is_repaired() {
    let directory = Directory::new("broken");
    let thd = &mut Thd::new(1);
    let name = directory.0.join("t").to_string_lossy().into_owned();
    let mut table = make_table(thd, &name, &["int not null", "varchar(9) not null"]);
    table.close().unwrap();
    std::fs::write(format!("{name}.CSV"), "1,\"a\"\n2,\"b\"\n3,\"c\n4,\"d\"\n").unwrap();
    table.open_engine(thd, 0).unwrap();
    assert_eq!(table.ha_check(thd, 0), HaAdmin::Corrupt);
    assert_eq!(table.ha_rnd_init(thd, true), Err(HaError::CRASHED_ON_USAGE));
    assert_eq!(table.ha_repair(thd, 0), HaAdmin::Ok);
    let mut ids = Vec::new();
    scan(thd, &mut table, |_, _, id| ids.push(id));
    assert_eq!(ids, [1, 2]);
    assert_eq!(std::fs::read(format!("{name}.CSV")).unwrap(), b"1,\"a\"\n2,\"b\"\n");
    assert_eq!(table.ha_check(thd, 0), HaAdmin::Ok);
}
