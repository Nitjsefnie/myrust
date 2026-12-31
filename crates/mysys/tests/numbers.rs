//! Expected values are what MySQL 9.7.4 answers to the statement beside them. `tools/oracle.py` compares far more.

use mysys::decimal::*;
use mysys::dtoa::*;
use mysys::int2str::{ll2str, llstr};
use mysys::my_decimal::*;
use mysys::my_time::*;
use mysys::{DateVal, MyDecimal, MysqlTime, TimeVal};

fn d(s: &str) -> MyDecimal {
    MyDecimal::from_ascii(s.as_bytes())
}

/// The value of an operation that writes a decimal and must succeed.
fn calc(f: impl FnOnce(&mut MyDecimal) -> i32) -> String {
    let mut to = MyDecimal::ZERO;
    assert_eq!(f(&mut to) & E_DEC_FATAL_ERROR, 0);
    to.to_string()
}

#[test]
fn decimals() {
    let round = |s, scale, mode| calc(|to| decimal_round(&d(s), to, scale, mode));
    // CAST(99999999999999999999.99999 AS DECIMAL(65,2)), CAST(-0.005 AS DECIMAL(5,2))
    assert_eq!(
        round("99999999999999999999.99999", 2, DecimalRoundMode::HalfUp),
        "100000000000000000000.00"
    );
    assert_eq!(round("-0.005", 2, DecimalRoundMode::HalfUp), "-0.01");
    // ROUND(-2.5), ROUND(1234.5678, -2), TRUNCATE(-1.999, 2), FLOOR(-1.5), CEILING(-1.5)
    assert_eq!(round("-2.5", 0, DecimalRoundMode::HalfUp), "-3");
    assert_eq!(round("1234.5678", -2, DecimalRoundMode::HalfUp), "1200");
    assert_eq!(round("-1.999", 2, DecimalRoundMode::Truncate), "-1.99");
    assert_eq!(round("-1.5", 0, DecimalRoundMode::Floor), "-2");
    assert_eq!(round("-1.5", 0, DecimalRoundMode::Ceiling), "-1");
    // 10 % 3.3, -7.5 % 2, 0.1 + 0.2, 123456789.123456789 * 987654321.987654321
    assert_eq!(calc(|to| decimal_mod(&d("10"), &d("3.3"), to)), "0.1");
    assert_eq!(calc(|to| decimal_mod(&d("-7.5"), &d("2"), to)), "-1.5");
    assert_eq!(calc(|to| decimal_add(&d("0.1"), &d("0.2"), to)), "0.3");
    assert_eq!(
        calc(|to| decimal_mul(&d("123456789.123456789"), &d("987654321.987654321"), to)),
        "121932631356500531.347203169112635269"
    );
    let mut to = MyDecimal::ZERO;
    assert_eq!(decimal_div(&d("1"), &d("0.00"), &mut to, 4), E_DEC_DIV_ZERO);
    assert_eq!(
        my_decimal_mul(&mut (), 0, &mut to, &d("1e60"), &d("1e60")),
        E_DEC_OVERFLOW
    );
    assert_eq!(to.to_string(), "9".repeat(65));
    // The example of decimal2bin() in mysys/decimal.cc.
    let mut bin = [0; 7];
    assert_eq!(decimal2bin(&d("1234567890.1234"), &mut bin, 14, 4), E_DEC_OK);
    assert_eq!(bin, [0x81, 0x0d, 0xfb, 0x38, 0xd2, 0x04, 0xd2]);
}

#[test]
fn doubles() {
    // SELECT 1e15, 1e16, 0.00001e0, ...
    let mut buf = [0; FLOATING_POINT_BUFFER];
    for (x, want) in [
        (1e15, "1e15"),
        (1e16, "1e16"),
        (0.00001, "0.00001"),
        (1.0 / 3.0, "0.3333333333333333"),
        (f64::MAX, "1.7976931348623157e308"),
        (4.9e-324, "5e-324"),
        (123456789012345678.0, "1.2345678901234568e17"),
    ] {
        let (len, error) = my_gcvt(x, GcvtArg::Double, MY_GCVT_MAX_FIELD_WIDTH, &mut buf);
        assert_eq!((std::str::from_utf8(&buf[..len]).unwrap(), error), (want, false));
    }
    let (len, _) = my_gcvt(1.1f32 as f64, GcvtArg::Float, MY_GCVT_MAX_FIELD_WIDTH, &mut buf);
    assert_eq!(&buf[..len], b"1.1");
    // CAST('  -12.5e-1x' AS DOUBLE)
    assert_eq!(
        my_strtod(b"  -12.5e-1x"),
        Strtod {
            value: -1.25,
            end: 10,
            overflow: false
        }
    );
    assert_eq!(
        my_strtod(b"-1e309"),
        Strtod {
            value: -f64::MAX,
            end: 6,
            overflow: true
        }
    );
}

#[test]
fn integers() {
    let mut buf = [0; 65];
    let len = llstr(i64::MIN, &mut buf);
    assert_eq!(&buf[..len], b"-9223372036854775808");
    // CONV(-17, 10, -16), CONV(255, 10, 2)
    let len = ll2str(-17, &mut buf, -16, true).unwrap();
    assert_eq!(&buf[..len], b"-11");
    let len = ll2str(255, &mut buf, 2, true).unwrap();
    assert_eq!(&buf[..len], b"11111111");
    assert_eq!(ll2str(1, &mut buf, 37, true), None);
}

#[test]
fn times() {
    let t = MysqlTime {
        year: 2024,
        month: 2,
        day: 29,
        hour: 12,
        minute: 34,
        second: 56,
        second_part: 789_000,
        time_type: TimestampType::Datetime,
        ..MysqlTime::default()
    };
    // TIMESTAMP'2024-02-29 12:34:56' + 0, CAST(TIMESTAMP'2024-02-29 12:34:56.789' AS DECIMAL(20,3))
    assert_eq!(TIME_to_ulonglong_datetime(&t), 20240229123456);
    let mut dec = MyDecimal::ZERO;
    datetime_to_decimal(&t, &mut dec);
    assert_eq!(dec, d("20240229123456.789"));
    assert_eq!(
        TIME_from_longlong_datetime_packed(TIME_to_longlong_datetime_packed(&t)),
        t
    );
}

/// Edges of reading and of arithmetic; `tools/oracle_time.py` compares many more.
#[test]
fn reading_and_adding_times() {
    let read = |s: &str| {
        let (mut t, mut status) = (MysqlTime::default(), MysqlTimeStatus::default());
        let failed = str_to_datetime(s.as_bytes(), &mut t, TIME_NO_INVALID_DATES, &mut status);
        let mut buf = [0; MAX_DATE_STRING_REP_LENGTH];
        let len = my_TIME_to_str(&t, &mut buf, 6);
        (
            failed,
            String::from_utf8_lossy(&buf[..len]).into_owned(),
            status.warnings,
        )
    };
    for (text, failed, value, warnings) in [
        ("69-1-2", false, "2069-01-02", 0),
        ("20010203040506.1234567", false, "2001-02-03 04:05:06.123456", 0),
        ("2001-02-03 04:05:06+01:30", false, "2001-02-03 04:05:06.000000+1:30", 0),
        ("2001-02-29", true, "", MYSQL_TIME_WARN_OUT_OF_RANGE),
        ("0000-00-00", false, "0000-00-00", 0),
        ("", true, "", MYSQL_TIME_WARN_TRUNCATED),
    ] {
        assert_eq!(read(text), (failed, value.to_string(), warnings), "{text}");
    }
    let time = |s: &str| {
        let mut t = MysqlTime::default();
        assert!(!str_to_time(s.as_bytes(), &mut t, &mut MysqlTimeStatus::default(), 0));
        TimeVal::from(&t)
    };
    let max = time("838:59:59");
    assert_eq!((max, time("900:00:00")), (TimeVal::extreme_value(false), max));
    assert_eq!(max.add(time("0:0:0.000001"), false), None);
    assert_eq!(time("-0:0:59.95").adjust_fraction(1, true), time("-0:1:0"));
    assert_eq!(time("-0:0:0.4").adjust_fraction(0, true), TimeVal::ZERO);
    let month = Interval {
        month: 1,
        ..Interval::default()
    };
    assert_eq!(
        DateVal::new(2024, 1, 31).add(&month, false),
        Some(DateVal::new(2024, 2, 29))
    );
    assert_eq!(DateVal::new(9999, 12, 1).add(&month, false), None);
}
