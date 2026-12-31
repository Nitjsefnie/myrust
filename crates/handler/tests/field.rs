//! Values stored in a column of each type, with their warnings, against `field.tsv`: what MySQL 9.7.4 answered to `tools/field_cases.py`.

use handler::*;
use mysys::{MyDecimal, MysqlTime};
use session::{CheckFields, MODE_STRICT_ALL_TABLES, Reported, Thd};
use std::cmp::Ordering;
use strings::*;

/// A column as CREATE TABLE has it, with what the parser does for it.
fn column_of(thd: &mut Thd, text: &str, default_charset: &'static CharsetInfo) -> Result<CreateField, Reported> {
    let (name, rest) = text.split_at(text.find([' ', '(']).unwrap_or(text.len()));
    let (args, rest) = match rest.strip_prefix('(') {
        Some(rest) => rest.split_once(')').unwrap(),
        None => ("", rest),
    };
    let modifier = |word: &str, flag| if rest.contains(word) { flag } else { 0 };
    let flags = modifier("not null", NOT_NULL_FLAG)
        | modifier("unsigned", UNSIGNED_FLAG)
        | modifier("zerofill", ZEROFILL_FLAG | UNSIGNED_FLAG)
        | modifier("auto_increment", AUTO_INCREMENT_FLAG | NOT_NULL_FLAG);
    let word_after = |word: &str| {
        rest.split_once(word)
            .map(|(_, rest)| rest.split(' ').next().unwrap().as_bytes())
    };
    let charset = match (word_after("collate "), word_after("character set ")) {
        (Some(name), _) => find_by_name(name).unwrap(),
        (_, Some(b"binary")) => my_charset_bin,
        (_, Some(name)) => find_primary(name).unwrap(),
        _ if name.contains("binary") || name.contains("blob") || name == "vector" => my_charset_bin,
        _ => default_charset,
    };
    let default = rest.split_once("default '").map(|(_, rest)| {
        let text = rest.split('\'').next().unwrap();
        ConstantValue::Str(SqlString::from_bytes(text.as_bytes(), my_charset_utf8mb4_0900_ai_ci))
    });
    let (mut length, mut decimals) = match args.split_once(',') {
        Some((length, decimals)) => (Some(length), Some(decimals)),
        None => (Some(args).filter(|a| !a.is_empty()), None),
    };
    use FieldType::*;
    let field_type = match name {
        "tinyint" => Tiny,
        "smallint" => Short,
        "mediumint" => Int24,
        "int" => Long,
        "bigint" => Longlong,
        "float" => Float,
        "double" => Double,
        "decimal" => Newdecimal,
        "year" => Year,
        "date" => Date,
        "time" => Time2,
        "datetime" => Datetime2,
        "timestamp" => Timestamp2,
        "char" | "binary" => String,
        "varchar" | "varbinary" => Varchar,
        "tinyblob" | "tinytext" => TinyBlob,
        "text" | "blob" => Blob,
        "mediumblob" | "mediumtext" => MediumBlob,
        "longblob" | "longtext" => LongBlob,
        "bit" => Bit,
        "enum" => Enum,
        "set" => Set,
        "json" => Json,
        "vector" => Vector,
        _ => Geometry,
    };
    let geometry_type = match name {
        "point" => GeometryType::Point,
        "multipolygon" => GeometryType::Multipolygon,
        "geometrycollection" => GeometryType::Geometrycollection,
        _ => GeometryType::Geometry,
    };
    let bytes = match (name, length) {
        ("vector", n) => Some((n.map_or(2048, |n| n.parse::<u32>().unwrap()) * VECTOR_PRECISION).to_string()),
        ("char" | "bit", None) => Some("1".to_owned()),
        _ => None,
    };
    length = bytes.as_deref().or(length);
    let mut interval = None;
    if matches!(field_type, Enum | Set) {
        let names = args.split("',").map(|v| {
            let v = v.strip_prefix('\'').unwrap();
            let v = v.strip_suffix('\'').unwrap_or(v);
            v.replace("''", "'").replace("\\\\", "\\").into_bytes().into()
        });
        interval = Some(std::sync::Arc::new(Typelib { names: names.collect() }));
        (length, decimals) = (None, None);
    } else if field_type.is_temporal() {
        (length, decimals) = (None, length);
    }
    let mut column = CreateField::init(
        thd,
        "c",
        field_type,
        length.map(str::as_bytes),
        decimals.map(str::as_bytes),
        flags,
        default,
        false,
        false,
        b"",
        None,
        Vec::new(),
        Some(charset),
        true,
        geometry_type,
        None,
        None,
        None,
        None,
        HiddenType::Visible,
        false,
    )?;
    column.interval = interval;
    column.is_unsigned = flags & UNSIGNED_FLAG != 0;
    column.is_zerofill = flags & ZEROFILL_FLAG != 0;
    Ok(column)
}

/// The field of a type as the cases write it.
fn field_of(thd: &mut Thd, sql_type: &str) -> Field {
    let place = FieldPlace {
        offset: 3,
        null_bit: 6,
        ..FieldPlace::default()
    };
    let column = column_of(thd, sql_type, my_charset_utf8mb4_0900_ai_ci).unwrap();
    column.make_field(place).unwrap()
}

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

/// The conditions as SHOW WARNINGS and the client write them.
fn warnings_of(thd: &mut Thd) -> String {
    let conditions = thd.da().conditions.iter().map(|c| {
        let text = String::from_utf8_lossy(&c.message_text).into_owned();
        format!("{:?} {} {}", c.severity, c.mysql_errno, text.replace('\\', "\\\\"))
    });
    conditions.collect::<Vec<_>>().join(" | ")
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
        thd.strict_error_handler = true;
        thd.is_insert = true;
        thd.check_for_truncated_fields = CheckFields::Warn;
        thd.da().reset_conditions();
        let row = &mut Record::new(400, 1);
        store(thd, field, row, kind, text);
        let mut ours = vec![warnings_of(thd)];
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
        let warnings = warnings_of(thd);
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
    let mut out = vec![warnings_of(thd)];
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
