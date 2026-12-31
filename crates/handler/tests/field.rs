//! Values stored in a column of each type, with their warnings, against `field.tsv`: what MySQL 9.7.4 answered to `tools/field_cases.py`.

use handler::*;
use mysys::{MyDecimal, MysqlTime};
use session::{CheckFields, MODE_STRICT_ALL_TABLES, Thd};
use strings::{SqlString, find_primary, my_charset_bin, my_charset_utf8mb4_0900_ai_ci};

/// The field of a type as the cases write it.
fn field_of(thd: &mut Thd, sql_type: &str) -> Field {
    let (name, rest) = sql_type.split_at(sql_type.find([' ', '(']).unwrap_or(sql_type.len()));
    let (args, rest) = match rest.strip_prefix('(') {
        Some(rest) => rest.split_once(')').unwrap(),
        None => ("", rest),
    };
    let modifier = |word: &str, flag| if rest.contains(word) { flag } else { 0 };
    let flags =
        NOT_NULL_FLAG | modifier("unsigned", UNSIGNED_FLAG) | modifier("zerofill", ZEROFILL_FLAG | UNSIGNED_FLAG);
    let charset = match rest.split_once("character set ") {
        Some((_, name)) => find_primary(name.as_bytes()).unwrap(),
        None => my_charset_bin,
    };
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
        "tinyblob" => TinyBlob,
        "text" => Blob,
        "bit" => Bit,
        "enum" => Enum,
        "set" => Set,
        _ => panic!("{name}"),
    };
    let mut interval = None;
    if matches!(field_type, Enum | Set) {
        let names = args
            .split(',')
            .map(|v| v.trim_matches('\'').as_bytes().into())
            .collect();
        interval = Some(std::sync::Arc::new(Typelib { names }));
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
        None,
        false,
        false,
        b"",
        None,
        Vec::new(),
        Some(charset),
        true,
        GeometryType::Geometry,
        None,
        None,
        None,
        None,
        HiddenType::Visible,
        false,
    )
    .unwrap();
    column.interval = interval;
    column.is_unsigned = flags & UNSIGNED_FLAG != 0;
    column.is_zerofill = flags & ZEROFILL_FLAG != 0;
    let place = FieldPlace {
        offset: 3,
        null_bit: 6,
        ..FieldPlace::default()
    };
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
        let conditions = thd.da().conditions.iter().map(|c| {
            let text = String::from_utf8_lossy(&c.message_text).into_owned();
            format!("{:?} {} {}", c.severity, c.mysql_errno, text.replace('\\', "\\\\"))
        });
        let mut ours = vec![conditions.collect::<Vec<_>>().join(" | ")];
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
    let shown = wrong
        .iter()
        .step_by(wrong.len().div_ceil(25).max(1))
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");
    assert!(wrong.is_empty(), "{} of {count} differ:\n{shown}", wrong.len());
}
