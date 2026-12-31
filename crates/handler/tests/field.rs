//! Values stored in a column of each type, with their warnings, against `field.tsv`: what MySQL 9.7.4 answered to `tools/field_cases.py`.

mod common;

use common::{column_of, field_of};
use handler::*;
use mysys::{MyDecimal, MysqlTime};
use session::{CheckFields, MODE_STRICT_ALL_TABLES, Thd};
use std::cmp::Ordering;
use strings::*;

fn store(thd: &mut Thd, field: &Field, row: &mut Record, kind: &str, text: &str) {
    let time = |text: &str| {
        let mut t = MysqlTime::default();
        let mut status = Default::default();
        assert!(!mysys::my_time::str_to_datetime(
            text.as_bytes(),
            &mut t,
            0,
            &mut status
        ));
        t
    };
    let _ = match kind {
        "s" => field.store_str(thd, row, text.as_bytes(), my_charset_utf8mb4_0900_ai_ci),
        "i" => match text.parse() {
            Ok(nr) => field.store_int(thd, row, nr, false),
            Err(_) => field.store_int(thd, row, text.parse::<u64>().unwrap() as i64, true),
        },
        "d" => field.store_decimal(thd, row, &MyDecimal::from_ascii(text.as_bytes())),
        "r" => field.store_real(thd, row, text.parse().unwrap()),
        "h" => {
            let bytes = (0..text.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap());
            field.store_str(thd, row, &bytes.collect::<Vec<u8>>(), my_charset_bin)
        }
        "D" => field.store_date(thd, row, mysys::DateVal::strip_time(&time(text))),
        "X" => field.store_datetime(thd, row, &time(text), 6),
        _ => {
            let mut t = MysqlTime::default();
            mysys::my_time::str_to_time(text.as_bytes(), &mut t, &mut Default::default(), 0);
            field.store_time(
                thd,
                row,
                mysys::sql_time::time_of(&t),
                if text.contains('.') { 4 } else { 0 },
            )
        }
    };
}

/// The conditions as SHOW WARNINGS gives them, in utf8mb3.
fn warnings_of(thd: &mut Thd) -> String {
    let conditions = thd.da().conditions.iter().map(|c| {
        let text = String::from_utf8_lossy(&c.message_text);
        let text = text.replace(|c| c > '\u{ffff}', "????");
        format!("{:?} {} {}", c.severity, c.mysql_errno, text)
    });
    conditions.collect::<Vec<_>>().join(" | ")
}

/// The same as the client writes it: a backslash twice.
fn client_warnings_of(thd: &mut Thd) -> String {
    warnings_of(thd).replace('\\', "\\\\")
}

/// Fails with some of the differences.
fn report(wrong: Vec<String>, count: usize) {
    let shown: Vec<_> = (wrong.iter())
        .step_by(wrong.len().div_ceil(25).max(1))
        .cloned()
        .collect();
    let shown = shown.join("\n");
    assert!(wrong.is_empty(), "{} of {count} differ:\n{shown}", wrong.len());
}

#[test]
fn stored_values_are_those_of_mysql() {
    let mut wrong = Vec::new();
    let mut count = 0;
    let mut current = (String::new(), None);
    for line in include_str!("field.tsv").lines() {
        let columns: Vec<&str> = line.split('\t').collect();
        let [sql_type, mode, kind, text, warnings, values @ ..] = &columns[..] else {
            panic!("{line}");
        };
        let thd = &mut Thd::new(1);
        if current.0 != *sql_type {
            current = (sql_type.to_string(), Some(field_of(thd, sql_type)));
        }
        let field = current.1.as_ref().unwrap();
        thd.variables.time_zone = Some(session::Str::Static("+01:00"));
        thd.user_time = 1_709_200_000_000_000;
        let modes = (mode.split(',')).map(|name| match name {
            "STRICT_ALL_TABLES" => MODE_STRICT_ALL_TABLES,
            "NO_ZERO_DATE" => session::MODE_NO_ZERO_DATE,
            "NO_ZERO_IN_DATE" => session::MODE_NO_ZERO_IN_DATE,
            "TIME_TRUNCATE_FRACTIONAL" => session::MODE_TIME_TRUNCATE_FRACTIONAL,
            _ => 0,
        });
        thd.variables.sql_mode = modes.sum();
        thd.is_ignore = mode.contains("IGNORE");
        thd.strict_error_handler = !thd.is_ignore;
        thd.is_insert = true;
        thd.check_for_truncated_fields = CheckFields::Warn;
        thd.da().reset_conditions();
        let row = &mut Record::new(400, 1);
        store(thd, field, row, kind, text);
        let mut ours = vec![client_warnings_of(thd)];
        let mut expected = vec![warnings.to_string()];
        if thd.da().is_error() {
            ours.push("-".to_owned());
            expected.extend(values.iter().map(|v| v.to_string()));
        } else {
            let thd = &mut Thd::new(1);
            thd.variables.time_zone = Some(session::Str::Static("+01:00"));
            let mut buf = SqlString::default();
            let value = field.val_str(thd, row, &mut buf).unwrap();
            ours.push(value.iter().map(|b| format!("{b:02X}")).collect());
            if *kind == "h" {
                ours.extend(["-".to_owned(), "-".to_owned(), "-".to_owned()]);
                expected.extend(values.iter().map(|v| v.to_string()));
                if ours != expected {
                    wrong.push(format!("{line}\n    ours {ours:?}"));
                }
                continue;
            }
            ours.push((field.val_int(thd, row).unwrap() as u64).to_string());
            ours.push(format!("{:?}", field.val_real(thd, row).unwrap()));
            let mut value = field.val_decimal(thd, row).unwrap();
            mysys::decimal::decimal_round_in_place(&mut value, 30, mysys::decimal::DecimalRoundMode::HalfUp);
            // CAST AS DECIMAL(65,30) has its own limit.
            let limit = MyDecimal::from_ascii(format!("{0}.{0:.30}", "9".repeat(35)).as_bytes());
            if value.intg > 35 && !value.is_zero() {
                let sign = value.sign;
                value = limit;
                value.sign = sign;
            }
            ours.push(format!("{value:?}").split(' ').next().unwrap().to_owned());
            for (i, v) in values.iter().enumerate() {
                // The same number in another form is the same.
                let same = match i {
                    2 => v.parse::<f64>().ok() == ours[i + 1].parse::<f64>().ok(),
                    3 => MyDecimal::from_ascii(v.as_bytes()) == value,
                    _ => false,
                };
                expected.push(if same { ours[i + 1].clone() } else { v.to_string() });
            }
        }
        count += 1;
        if ours != expected {
            wrong.push(format!(
                "{sql_type} [{mode}] {kind} {text:?}\n    MySQL {expected:?}\n    ours  {ours:?}"
            ));
        }
    }
    report(wrong, count);
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The metadata of a column as an event of the binary log is read (`table_def`).
fn metadata_number(field: &Field, metadata: &[u8]) -> u32 {
    match (metadata, field.kind.clone()) {
        ([], _) => 0,
        ([one], _) => *one as u32,
        ([a, b], FieldKind::Varstring { .. } | FieldKind::Bit { .. }) => *b as u32 * 256 + *a as u32,
        ([a, b, ..], _) => *a as u32 * 256 + *b as u32,
    }
}

/// What `field_ops.tsv` says of the values of one column.
struct Column {
    sql_type: String,
    field: Field,
    metadata: u32,
    /// The values so far, with their rank in ORDER BY.
    rows: Vec<(Record, u32)>,
}

/// All ways to compare agree with ORDER BY.
fn compare_all(column: &Column, row: &Record, rank: u32) -> Option<String> {
    let field = &column.field;
    let key_of = |row: &Record| {
        let length = if field.is_blob() {
            400
        } else {
            field.key_length() as usize
        };
        let mut key = vec![0xaa; length + 2];
        field.get_key_image(row, &mut key, length);
        (key, length)
    };
    let sort_key = |row: &Record| {
        let length = if field.is_str() {
            1200
        } else {
            field.pack_length() as usize
        };
        let mut key = vec![0; length];
        let n = field.make_sort_key(0, row, &mut key, None);
        key.truncate(n);
        key
    };
    let (own_key, own_sort_key) = (key_of(row).0, sort_key(row));
    for (other, other_rank) in &column.rows {
        let expected = rank.cmp(other_rank);
        let (key, length) = key_of(other);
        let answers = [
            field.cmp(0, row, other),
            own_sort_key.cmp(&sort_key(other)),
            field.key_cmp(0, row, &key, length),
            field.key_cmp_keys(0, &own_key, &key),
        ];
        // A sort key of fixed length ends in zeros, and so does the weight of a text that ends in them.
        let zeros = own_sort_key.contains(&0) || sort_key(other).contains(&0);
        let same = zeros && field.is_str() && answers[1] == Ordering::Equal;
        if answers
            != [
                expected,
                if same { Ordering::Equal } else { expected },
                expected,
                expected,
            ]
        {
            return Some(format!("rank {rank} and {other_rank}: {answers:?}"));
        }
        if expected != Ordering::Equal && field.cmp_binary(row, other, u32::MAX) == Ordering::Equal {
            return Some("cmp_binary".to_owned());
        }
    }
    None
}

fn check_value(column: &mut Column, values: &[&str]) -> Vec<String> {
    let [text, rank, partition, packed, casts @ ..] = values else {
        panic!("{values:?}");
    };
    let mut wrong = Vec::new();
    let field = &column.field;
    let thd = &mut Thd::new(1);
    thd.variables.time_zone = Some(session::Str::Static("+01:00"));
    thd.user_time = 1_709_200_000_000_000;
    thd.variables.sql_mode = 0;
    thd.check_for_truncated_fields = CheckFields::Warn;
    let mut row = Record::new(400, 1);
    if *text == "NULL" {
        field.set_null(thd, &mut row);
    } else {
        let text = text.replace("\\0", "\0");
        let _ = field.store_str(thd, &mut row, text.as_bytes(), my_charset_utf8mb4_0900_ai_ci);
        if let Some(what) = compare_all(column, &row, rank.parse().unwrap()) {
            wrong.push(what);
        }
        let mut ours = Vec::new();
        field.pack(&row, &mut ours, usize::MAX);
        if hex(&ours) != *packed {
            wrong.push(format!("packed {packed}, ours {}", hex(&ours)));
        }
        let mut other = Record::new(400, 1);
        let read = field.unpack(thd, &mut other, &ours, column.metadata);
        if read != ours.len() || field.cmp_binary(&row, &other, u32::MAX) != Ordering::Equal {
            wrong.push(format!("unpacked {read} of {} bytes", ours.len()));
        }
        // A prefix of a VARCHAR or blob, else the whole value.
        let length = if field.is_blob() {
            400
        } else {
            field.key_length() as usize
        };
        let mut key = vec![0xaa; length + 2];
        field.get_key_image(&row, &mut key, length);
        let mut other = Record::new(400, 1);
        field.set_key_image(thd, &mut other, &key, length);
        if field.cmp(0, &row, &other) != Ordering::Equal {
            wrong.push(format!("key image {}", hex(&key)));
        }
    }
    if *partition != "-" {
        let (mut nr, mut nr2) = (1, 4);
        field.hash(&row, &mut nr, &mut nr2);
        if (nr as u32 % 31).to_string() != *partition {
            wrong.push(format!("partition {partition}, ours {}", nr as u32 % 31));
        }
    }
    for (i, answer) in casts.chunks(2).enumerate() {
        thd.da().reset_conditions();
        let flags = mysys::my_time::TIME_NO_DATE_FRAC_WARN;
        let is_null = field.is_null(&row);
        let value: Option<MysqlTime> = match i {
            _ if is_null => None,
            0 => field.val_date(thd, &row, flags).unwrap().map(Into::into),
            1 => (field.val_datetime(thd, &row, flags).unwrap()).map(|t| MysqlTime {
                time_type: mysys::my_time::TimestampType::Datetime,
                ..t
            }),
            _ => field.val_time(thd, &row).unwrap().map(Into::into),
        };
        let mut out = SqlString::default();
        let text = value.map_or("NULL".to_owned(), |t| {
            session::sql_time::my_TIME_to_str(&t, &mut out, if i == 0 { 0 } else { 6 });
            String::from_utf8_lossy(out.as_bytes()).into_owned()
        });
        let warnings = client_warnings_of(thd);
        if [&text, &warnings] != answer {
            wrong.push(format!("cast {i}: MySQL {answer:?}, ours {text} {warnings:?}"));
        }
    }
    if *text != "NULL" {
        column.rows.push((row, rank.parse().unwrap()));
    }
    wrong
}

/// CREATE TABLE of one column: the error of `init`, or the type in SHOW COLUMNS.
fn check_create(column: &str, mode: &str) -> String {
    let thd = &mut Thd::new(1);
    thd.variables.sql_mode = if mode.is_empty() { 0 } else { MODE_STRICT_ALL_TABLES };
    let created = column_of(thd, column, my_charset_latin1);
    let mut out = vec![client_warnings_of(thd)];
    if let Ok(column) = created.as_ref()
        && !thd.da().is_error()
    {
        let mut res = SqlString::new(my_charset_utf8mb4_0900_ai_ci);
        column.make_field(FieldPlace::default()).unwrap().sql_type(&mut res);
        out.push(String::from_utf8_lossy(res.as_bytes()).replace('\\', "\\\\"));
    }
    out.retain(|s| !s.is_empty());
    out.join(" | ")
}

#[test]
fn operations_are_those_of_mysql() {
    let mut wrong = Vec::new();
    let mut count = 0;
    let mut column = None;
    for line in include_str!("field_ops.tsv").lines() {
        count += 1;
        let columns: Vec<&str> = line.split('\t').collect();
        let thd = &mut Thd::new(1);
        match &columns[..] {
            ["E", text, mode, answer] => {
                let ours = check_create(text, mode);
                // The warnings of the parser.
                let answer: Vec<_> = answer.split(" | ").filter(|w| !w.starts_with("Warning 1681")).collect();
                let answer = answer.join(" | ");
                if ours != answer {
                    wrong.push(format!("{text} [{mode}]\n    MySQL {answer}\n    ours  {ours}"));
                }
            }
            ["M", a, b, answer] => {
                let mut real_type = |text: &str| field_of(thd, text).real_type();
                // SHOW COLUMNS names what was made of the type: the text of JSON or of a geometry is too long for a VARCHAR.
                let long = ["json", "geometry"].iter().any(|t| a == t || b == t);
                let ours = field_type_merge(real_type(a), real_type(b));
                let answer = real_type(answer);
                let same = ours.real_type_to_type() == answer.real_type_to_type();
                let different = !same && !(answer.is_blob() && (ours.is_blob() || (ours.is_simple_string() && long)));
                // A signed and an unsigned integer make a DECIMAL (`aggregate_type`), which the table does not know.
                let mixed = (*a == "bit(3)" || *b == "bit(3)") && answer == FieldType::Newdecimal;
                if different && !(mixed && ours == FieldType::Longlong) {
                    wrong.push(format!("{a} with {b}: MySQL {answer:?}, ours {ours:?}"));
                }
            }
            ["A", old, new, answer] => {
                let old_field = field_of(thd, old);
                let new_column = column_of(thd, new, my_charset_utf8mb4_0900_ai_ci).unwrap();
                let ours = old_field.is_equal(&new_column);
                if (ours == IsEqual::No) != answer.contains("Error 1846") {
                    wrong.push(format!("{old} to {new}: {ours:?}"));
                }
            }
            ["T", sql_type, shown, metadata] => {
                let field = field_of(thd, sql_type);
                let mut res = SqlString::new(my_charset_utf8mb4_0900_ai_ci);
                field.sql_type(&mut res);
                let mut ours = Vec::new();
                field.save_field_metadata(&mut ours);
                if res.as_bytes() != shown.as_bytes() || hex(&ours) != *metadata {
                    wrong.push(format!(
                        "{sql_type}: {} {}",
                        String::from_utf8_lossy(res.as_bytes()),
                        hex(&ours)
                    ));
                }
                column = Some(Column {
                    sql_type: sql_type.to_string(),
                    metadata: metadata_number(&field, &ours),
                    field,
                    rows: Vec::new(),
                });
            }
            ["V", values @ ..] => {
                let column = column.as_mut().unwrap();
                let differences = check_value(column, values);
                if !differences.is_empty() {
                    let differences = differences.join("\n    ");
                    wrong.push(format!("{} {:?}\n    {differences}", column.sql_type, values[0]));
                }
            }
            _ => panic!("{line}"),
        }
    }
    report(wrong, count);
}

/// Values that go from a column to another, against `field_copy.tsv` of `tools/field_copy.py`.
#[test]
fn copied_values_are_those_of_mysql() {
    let mut wrong = Vec::new();
    let mut count = 0;
    let mut pair = None;
    for line in include_str!("field_copy.tsv").lines() {
        let thd = &mut Thd::new(1);
        thd.variables.time_zone = Some(session::Str::Static("+01:00"));
        thd.user_time = 1_709_200_000_000_000;
        thd.variables.sql_mode = 0;
        let columns: Vec<&str> = line.split('\t').collect();
        if let ["P", source, target, from_nullable, to_nullable, values] = columns[..] {
            let mut field = |sql_type: &str, nullable: &str| {
                let place = FieldPlace {
                    offset: 3,
                    null_bit: 6,
                    ..FieldPlace::default()
                };
                let mut column = column_of(thd, sql_type, my_charset_utf8mb4_0900_ai_ci).unwrap();
                column.is_nullable = nullable == "1";
                column.flags = column.flags & !NOT_NULL_FLAG | if column.is_nullable { 0 } else { NOT_NULL_FLAG };
                column.make_field(place).unwrap()
            };
            let (from, to) = (field(source, from_nullable), field(target, to_nullable));
            let rows: Vec<_> = values
                .split('|')
                .map(|value| {
                    let mut row = Record::new(1300, 1);
                    if value == "NULL" {
                        from.set_null(thd, &mut row);
                    } else {
                        store(thd, &from, &mut row, "s", value);
                    }
                    row
                })
                .collect();
            pair = Some((line, from, to, rows));
            continue;
        }
        let (what, from, to, rows): &(&str, Field, Field, Vec<Record>) = pair.as_ref().unwrap();
        let [kind, warnings, values] = columns[..] else {
            panic!("{line}")
        };
        if kind.ends_with('S') {
            thd.variables.sql_mode = MODE_STRICT_ALL_TABLES;
        }
        thd.strict_error_handler = true;
        thd.is_insert = kind.starts_with('I');
        thd.check_for_truncated_fields = CheckFields::Warn;
        thd.da().reset_conditions();
        let copy = CopyField::new(thd, to, from, from.is_nullable(), false, false);
        let mut ours = Vec::new();
        for from_row in rows {
            let row = &mut Record::new(1300, 1);
            if kind.starts_with('A') {
                copy.copy(thd, to, row, from, from_row, false, None);
            } else {
                let _ = field_conv(thd, to, row, from, from_row, Saving::default());
            }
            if thd.da().is_error() {
                ours.clear();
                break;
            }
            ours.push(if to.is_null(row) {
                "NULL".to_owned()
            } else {
                let mut buf = SqlString::default();
                hex(to.val_str(thd, row, &mut buf).unwrap()).to_uppercase()
            });
            thd.da().current_row_for_condition += 1;
        }
        count += 1;
        let ours = [warnings_of(thd), ours.join("|")];
        if ours != [warnings, values] {
            wrong.push(format!(
                "{what}\n  {kind}\n    MySQL {warnings:?} {values}\n    ours  {:?} {}",
                ours[0], ours[1]
            ));
        }
    }
    report(wrong, count);
}
