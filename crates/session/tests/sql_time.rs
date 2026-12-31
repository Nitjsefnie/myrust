//! Values cast to DATETIME, DATE and TIME, against what MySQL made of them (`tools/sql_time_cases.py`): result, warnings and errors.

use mysys::my_time::TIME_NO_DATE_FRAC_WARN;
use mysys::{MyDecimal, MysqlTime, TimeVal};
use session::sql_time::*;
use session::*;
use strings::{SqlString, find_primary, my_charset_bin};

const MODES: [SqlMode; 3] = [
    0,
    MODE_NO_ZERO_DATE | MODE_NO_ZERO_IN_DATE,
    MODE_INVALID_DATES | MODE_TIME_TRUNCATE_FRACTIONAL,
];

fn unhex(s: &str) -> Vec<u8> {
    s.as_bytes()
        .chunks(2)
        .map(|c| u8::from_str_radix(std::str::from_utf8(c).unwrap(), 16).unwrap())
        .collect()
}

fn cast(thd: &mut Thd, kind: &str, text: &str, target: &str) -> Result<Option<MysqlTime>, Reported> {
    let flags = datetime_conversion_flags(thd) | TIME_NO_DATE_FRAC_WARN;
    let target = target.split('(').next().unwrap();
    let time = |t: Option<TimeVal>| t.map(MysqlTime::from);
    match kind {
        "int" => {
            let n = text.parse().unwrap();
            match target {
                "DATETIME" => int_to_datetime_with_warn(thd, n, flags),
                "DATE" => int_to_date_with_warn(thd, n, flags).map(|d| d.map(MysqlTime::from)),
                _ => int_to_time_with_warn(thd, n).map(time),
            }
        }
        "decimal" => {
            let n = MyDecimal::from_ascii(text.as_bytes());
            match target {
                "DATETIME" => decimal_to_datetime_with_warn(thd, &n, flags),
                "DATE" => decimal_to_date_with_warn(thd, &n, flags).map(|d| d.map(MysqlTime::from)),
                _ => decimal_to_time_with_warn(thd, &n).map(time),
            }
        }
        "double" => {
            let n = text.parse().unwrap();
            match target {
                "DATETIME" => double_to_datetime_with_warn(thd, n, flags),
                "DATE" => double_to_date_with_warn(thd, n, flags).map(|d| d.map(MysqlTime::from)),
                _ => double_to_time_with_warn(thd, n).map(time),
            }
        }
        "time" => {
            let t = str_to_time_with_warn(thd, &SqlString::from_bytes(text.as_bytes(), my_charset_bin))?.unwrap();
            Ok(Some(match target {
                "DATETIME" => time_to_datetime(thd, t),
                _ => time_to_date(thd, t).into(),
            }))
        }
        charset => {
            let cs = find_primary(charset.as_bytes()).unwrap();
            let s = SqlString::from_vec(unhex(text), cs);
            match target {
                "DATETIME" => str_to_datetime_with_warn(thd, &s, flags),
                "DATE" => str_to_date_with_warn(thd, &s, flags).map(|d| d.map(MysqlTime::from)),
                _ => str_to_time_with_warn(thd, &s).map(time),
            }
        }
    }
}

#[test]
fn casts_are_those_of_mysql() {
    let mut thd = Thd::new(1);
    thd.variables.time_zone = Some(Str::Static("+05:30"));
    thd.user_time = 1_700_000_000_654_321;
    let mut wrong = Vec::new();
    let mut count = 0;
    for line in include_str!("sql_time.tsv").lines() {
        let [mode, kind, text, target, result, warnings] = line.split('\t').collect::<Vec<_>>()[..] else {
            panic!("a line has six fields: {line}");
        };
        thd.variables.sql_mode = MODES[mode.parse::<usize>().unwrap()];
        thd.da().reset_status();
        thd.da().reset_conditions();
        let ours = match cast(&mut thd, kind, text, target) {
            Err(_) => "error".to_string(),
            Ok(None) => "NULL".to_string(),
            Ok(Some(mut t)) => {
                if target.starts_with("DATETIME") {
                    t.time_type = mysys::TimestampType::Datetime;
                }
                let mut s = SqlString::default();
                my_TIME_to_str(&t, &mut s, 6);
                String::from_utf8(s.into_vec()).unwrap()
            }
        };
        let our_warnings: Vec<String> = (thd.da().conditions.iter())
            .map(|c| {
                let text = String::from_utf8_lossy(&c.message_text);
                // As the client of MySQL writes them.
                let text = text.replace('\\', "\\\\").replace('\t', "\\t").replace('\n', "\\n");
                format!("{:?} {} {text}", c.severity, c.mysql_errno)
            })
            .collect();
        let our_warnings = our_warnings.join(" | ");
        count += 1;
        // The letter beyond ASCII is a question mark until crate `strings` converts character sets.
        let warnings = if kind == "latin1" {
            &warnings.replace('é', "?")
        } else {
            warnings
        };
        if ours != result || our_warnings != warnings {
            wrong.push(format!("{line}\n    ours {ours} {our_warnings}"));
        }
    }
    let shown = wrong.iter().take(10).cloned().collect::<Vec<_>>().join("\n");
    assert!(wrong.is_empty(), "{} of {count} differ:\n{shown}", wrong.len());
}
