//! The Rust half of `tools/oracle_time.py`: the same calls on the same pseudo-random operands as its C++ half, one line each.

use mysys::decimal::LlDiv;
use mysys::my_time::*;
use mysys::sql_time::{lldiv_t_to_datetime, lldiv_t_to_time};
use mysys::tztime::*;
use mysys::{DateVal, MysqlTime, TimeVal, TimestampType};

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }

    fn u(&mut self, n: u64) -> u32 {
        self.below(n) as u32
    }

    fn flip(&mut self) -> bool {
        self.below(2) != 0
    }

    fn pick(&mut self, s: &[u8]) -> u8 {
        s[self.below(s.len() as u64) as usize]
    }

    fn digits(&mut self, s: &mut Vec<u8>, n: u64) {
        for _ in 0..n {
            s.push(b'0' + self.below(10) as u8);
        }
    }

    fn pad2(&mut self, s: &mut Vec<u8>, v: u64) {
        if v < 10 && self.below(5) != 0 {
            s.push(b'0');
        }
        s.extend(v.to_string().bytes());
    }

    fn number2(&mut self, s: &mut Vec<u8>, max: u64) {
        let v = self.below(max);
        self.pad2(s, v);
    }

    /// Mostly 59, for what rounding carries over.
    fn seconds(&mut self, s: &mut Vec<u8>, n: u64) {
        let v = if self.below(n) != 0 { 59 } else { self.below(61) };
        self.pad2(s, v);
    }

    fn delim(&mut self, s: &mut Vec<u8>, c: u8) {
        let c = if self.below(12) != 0 {
            c
        } else {
            self.pick(b"-:./ T@\t\n+")
        };
        s.push(c);
        if self.below(40) == 0 {
            s.push(self.pick(b" -:"));
        }
    }

    fn fraction(&mut self, s: &mut Vec<u8>) {
        if self.flip() {
            s.push(b'.');
            let n = self.below(10);
            self.digits(s, n);
        }
    }

    fn tail(&mut self, s: &mut Vec<u8>) {
        if self.below(4) == 0 {
            s.push(self.pick(b"+-"));
            self.number2(s, 16);
            s.push(b':');
            self.number2(s, 62);
        }
        if self.below(6) == 0 {
            s.push(self.pick(b" xe+-\n."));
        }
        if self.below(12) == 0 {
            let n = 1 + self.below(2);
            self.digits(s, n);
        }
    }

    fn text(&mut self) -> Vec<u8> {
        let mut s = Vec::new();
        if self.below(12) == 0 {
            s.push(self.pick(b" -\t"));
        }
        match self.below(5) {
            0 => {
                for _ in 0..self.below(16) {
                    if self.flip() {
                        let n = 1 + self.below(4);
                        self.digits(&mut s, n);
                    } else {
                        s.push(self.pick(b"-:./ T+e"));
                    }
                }
            }
            1 | 2 => {
                if self.below(6) != 0 {
                    self.digits(&mut s, 4);
                } else {
                    self.number2(&mut s, 100);
                }
                self.delim(&mut s, b'-');
                self.number2(&mut s, 14);
                self.delim(&mut s, b'-');
                self.number2(&mut s, 33);
                if self.below(4) != 0 {
                    self.delim(&mut s, b' ');
                    self.number2(&mut s, 25);
                    self.delim(&mut s, b':');
                    self.number2(&mut s, 61);
                    self.delim(&mut s, b':');
                    self.seconds(&mut s, 3);
                    self.fraction(&mut s);
                    self.tail(&mut s);
                }
            }
            3 => {
                let n = 1 + self.below(16);
                self.digits(&mut s, n);
                self.fraction(&mut s);
                self.tail(&mut s);
            }
            _ => {
                if self.below(3) == 0 {
                    s.push(b'-');
                }
                if self.below(3) == 0 {
                    self.number2(&mut s, 40);
                    s.push(b' ');
                }
                let max = if self.below(3) != 0 { 24 } else { 900 };
                self.number2(&mut s, max);
                self.delim(&mut s, b':');
                self.number2(&mut s, 61);
                if self.below(4) != 0 {
                    self.delim(&mut s, b':');
                    self.seconds(&mut s, 2);
                    self.fraction(&mut s);
                }
                self.tail(&mut s);
            }
        }
        s
    }

    fn number(&mut self) -> i64 {
        let mut s = Vec::new();
        let n = 1 + self.below(16);
        self.digits(&mut s, n);
        let n = std::str::from_utf8(&s).unwrap().parse::<i64>().unwrap();
        match self.below(4) {
            0 => -n,
            1 => [
                (10000, 10000000000),
                (13, 100000000),
                (32, 1000000),
                (24, 10000),
                (60, 100),
                (60, 1),
            ]
            .iter()
            .map(|&(max, unit)| self.below(max) as i64 * unit)
            .sum(),
            _ => n,
        }
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}

fn show(what: &str, t: &MysqlTime) {
    print!(
        "\t{what} {}-{}-{} {}:{}:{}.{} {} {} {}",
        t.year,
        t.month,
        t.day,
        t.hour,
        t.minute,
        t.second,
        t.second_part,
        t.neg as i32,
        t.time_type as i32,
        t.time_zone_displacement
    );
}

fn show_val(what: &str, v: Option<i64>) {
    match v {
        Some(v) => print!("\t{what} {v}"),
        None => print!("\t{what} none"),
    }
}

fn time(t: TimeVal) -> Option<i64> {
    Some(t.for_comparison())
}

fn date(t: DateVal) -> Option<i64> {
    Some(t.for_comparison() as i64)
}

fn show_status(s: &MysqlTimeStatus) {
    let d = &s.deprecation;
    print!(
        " w{} f{} n{} d{}",
        s.warnings, s.fractional_digits, s.nanoseconds, d.kind as i32
    );
    if d.kind != DeprecationKind::None {
        print!(" {} {} {} {}", d.delim_seen, d.colon as i32, d.position, hex(d.arg()));
    }
}

/// `%.17g`, for numbers of this size.
fn g17(x: f64) -> String {
    let digits = if x == 0.0 {
        1
    } else {
        x.abs().log10().floor() as i32 + 1
    };
    if digits < -3 {
        let s = format!("{x:.16e}");
        let (m, e) = s.split_once('e').unwrap();
        let m = m.trim_end_matches('0').trim_end_matches('.');
        let e: i32 = e.parse().unwrap();
        return format!("{m}e-{:02}", -e);
    }
    let s = format!("{x:.*}", (17 - digits).max(0) as usize);
    match s.contains('.') {
        true => s.trim_end_matches('0').trim_end_matches('.').to_string(),
        false => s,
    }
}

fn work(r: &mut Rng, zone: &TimeZone, mut t: MysqlTime, dec: u32) {
    let mut buf = [0; 64];
    let mut bin = [0; 8];
    let len = my_TIME_to_str(&t, &mut buf, dec);
    print!("\ts {}", String::from_utf8_lossy(&buf[..len]));
    let n = if t.time_type == TimestampType::DatetimeTz {
        (0, 0.0)
    } else {
        (TIME_to_ulonglong(&t), TIME_to_double(&t))
    };
    print!("\tn {} {}", n.0, g17(n.1));
    if t.time_type == TimestampType::Time {
        let v = TimeVal::from(&t);
        show_val("tv", time(v));
        print!(
            " {} {} {} {} {}",
            v.to_int_rounded(),
            v.to_int_truncated(),
            g17(v.to_double()),
            v.actual_decimals(),
            v.is_adjusted(dec) as i32
        );
        for round in [false, true] {
            let a = v.adjust_fraction(dec, round);
            show_val("adj", time(a));
            a.store_time(&mut bin, dec);
            print!(" {}", hex(&bin[..3 + fraction_bytes(dec)]));
            show_val("load", time(TimeVal::load_time(&bin, dec)));
        }
        let parts = (r.u(838), r.u(60), r.u(60), 1 + r.u(999999));
        let o = TimeVal::new(parts.0 % 2 == 1, parts.0, parts.1, parts.2, parts.3);
        show_val("add", v.add(o, r.flip()).and_then(time));
        let iv = Interval {
            hour: r.below(900),
            minute: if r.below(3) != 0 { 0 } else { r.below(60000) },
            second: r.below(100),
            second_part: r.below(2000000),
            neg: r.flip(),
            ..Interval::default()
        };
        show_val("addi", v.add_interval(&iv, r.flip()).and_then(time));
        show_val(
            "ns",
            v.add_nanoseconds_round(r.below(2000000000) as i64 - 1000000000)
                .and_then(time),
        );
        let mut f = t;
        my_time_adjust_frac(&mut f, dec, r.flip());
        show("frac", &f);
        print!(" {}", TIME_to_ulonglong_time_round(&t));
        let (y, m, d) = (1 + r.u(9998), 1 + r.u(12), 1 + r.u(28));
        let mut d = MysqlTime::from(DateVal::new(y, m, d));
        mix_date_and_time(&mut d, &t);
        show("mix", &d);
        return;
    }
    if t.time_type == TimestampType::DatetimeTz {
        t.time_type = TimestampType::Datetime;
    }
    let packed = TIME_to_longlong_datetime_packed(&t);
    print!("\tp {packed}");
    show("u", &TIME_from_longlong_datetime_packed(packed));
    let cut = r.flip();
    let mut f = t;
    f.time_type = TimestampType::Datetime;
    let mut w = 0;
    let rc = my_datetime_adjust_frac(&mut f, dec, &mut w, cut);
    show("frac", &f);
    print!(" {} {w}", rc as i32);
    if !rc {
        my_datetime_packed_to_binary(TIME_to_longlong_datetime_packed(&f), &mut bin, dec);
        print!(
            " {} {}",
            hex(&bin[..5 + fraction_bytes(dec)]),
            my_datetime_packed_from_binary(&bin, dec)
        );
    }
    let d = DateVal::strip_time(&t);
    show_val("d", date(d));
    for f in [8, 16, 32, 56] {
        print!(" {}", d.check_date(f));
    }
    let mut iv = Interval {
        neg: r.flip(),
        ..Interval::default()
    };
    let big = if r.below(8) != 0 { 1 } else { 1000000 };
    iv.year = if r.below(3) != 0 { 0 } else { r.below(300 * big) };
    iv.month = if r.flip() { 0 } else { r.below(500 * big) };
    iv.day = if r.flip() { 0 } else { r.below(50000 * big) };
    show_val("dadd", d.add(&iv, r.flip()).and_then(date));
    iv.hour = r.below(100 * big);
    iv.minute = r.below(3000 * big);
    iv.second = r.below(900000 * big);
    iv.second_part = r.below(3000000 * big);
    let int_type = INTERVALS[r.below(20) as usize];
    if t.month != 0 || t.year != 0 {
        let mut a = t;
        let mut w = 0;
        let rc = date_add_interval(&mut a, int_type, &iv, &mut w);
        print!("\ti{} {} {w}", int_type as u8, rc as i32);
        if !rc {
            show("", &a);
        }
    }
    if t.month == 0 || t.day == 0 {
        return;
    }
    let (week, year) = calc_week(&t, r.u(8));
    let day = calc_daynr(t.year, t.month, t.day);
    print!(
        "\tw {week} {year} {day} {} {}",
        calc_weekday(day, false),
        calc_weekday(day, true)
    );
    if t.day <= 28 {
        let (y, m, dd) = get_date_from_daynr(day);
        print!(" {y} {m} {dd}");
        show_val("dn", date(DateVal::from_day_number(d.day_number())));
        show_val("last", date(d.last_day_of_month()));
    }
    let (y, m, dd) = (1 + r.u(9999), 1 + r.u(12), 1 + r.u(28));
    let o = MysqlTime::datetime(y, m, dd, r.u(24), r.u(60), r.u(60), r.u(1000000));
    let (neg, sec, usec) = calc_time_diff(&t, &o, 1);
    print!("\tdiff {} {sec} {usec} {}", neg as i32, my_time_compare(&t, &o) as i32);
    let (g, gap) = my_system_gmt_sec(&t);
    print!("\tsys {g} {}", gap as i32);
    let (g, gap) = zone.TIME_to_gmt_sec(&t);
    print!("\tdb {g} {}", gap as i32);
}

const ATS: [(i64, u8); 10] = [
    (-1000000000, 1),
    (-500000000, 0),
    (0, 1),
    (300000000, 2),
    (315532800, 0),
    (915148800, 3),
    (1000000000, 1),
    (1003600000, 0),
    (1700000000, 2),
    (4000000000, 1),
];
const LEAPS: [(i64, i64); 5] = [
    (78796800, 1),
    (94694401, 2),
    (94694402, 3),
    (915148800, 4),
    (1230768003, 3),
];
const INTERVALS: [IntervalType; 20] = {
    use IntervalType::*;
    [
        Year,
        Quarter,
        Month,
        Week,
        Day,
        Hour,
        Minute,
        Second,
        Microsecond,
        YearMonth,
        DayHour,
        DayMinute,
        DaySecond,
        HourMinute,
        HourSecond,
        MinuteSecond,
        DayMicrosecond,
        HourMicrosecond,
        MinuteMicrosecond,
        SecondMicrosecond,
    ]
};

fn main() {
    let mut r = Rng(88172645463325252);
    let ttis = [(3600, false), (7200, true), (-34200, false), (20700, false)];
    let ttis = ttis.map(|(gmtoff, is_dst)| TranTypeInfo { gmtoff, is_dst }).to_vec();
    let leaps = LEAPS.map(|(trans, corr)| LsInfo { trans, corr }).to_vec();
    let info = TimeZoneInfo::new(&ATS, ttis, leaps).unwrap();
    info.range_starts().iter().for_each(|t| print!("{t} "));
    println!();
    let zone = TimeZone::Db(b"zone"[..].into(), info);
    let n: u32 = std::env::args().nth(1).and_then(|a| a.parse().ok()).unwrap_or(1000);
    for _ in 0..n {
        let s = r.text();
        let flags = if r.below(3) != 0 { r.u(64) & !4 } else { 0 };
        let dec = r.u(7);
        let truncate = flags & TIME_FRAC_TRUNCATE != 0;
        print!("{} {flags}", hex(&s));
        let (mut a, mut b) = (MysqlTime::default(), MysqlTime::default());
        (a.time_type, b.time_type) = (TimestampType::Date, TimestampType::Date);
        let (mut sa, mut sb) = (MysqlTimeStatus::default(), MysqlTimeStatus::default());
        let mut ra = str_to_datetime(&s, &mut a, flags, &mut sa);
        show("sd", &a);
        print!(" {}", ra as i32);
        show_status(&sa);
        if !ra {
            ra = datetime_add_nanoseconds_adjust_frac(&mut a, sa.nanoseconds, &mut sa.warnings, truncate);
            show("ns", &a);
            print!(" {} {}", ra as i32, sa.warnings);
        }
        let strict = if r.below(8) != 0 { 0 } else { TIME_STRICT_COLON };
        let rb = str_to_time(&s, &mut b, &mut sb, strict);
        show("st", &b);
        print!(" {}", rb as i32);
        show_status(&sb);
        if !rb {
            time_add_nanoseconds_adjust_frac(&mut b, sb.nanoseconds, &mut sb.warnings, truncate);
            show("ns", &b);
            print!(" {}", sb.warnings);
        }
        if !ra {
            work(&mut r, &zone, a, dec);
        }
        if !rb {
            work(&mut r, &zone, b, dec);
        }
        let mut nr = r.number();
        let rem = if r.flip() { 0 } else { r.below(1000000000) as i64 };
        let mut lld = LlDiv {
            quot: nr,
            rem: if nr < 0 { -rem } else { rem },
        };
        print!("\tnr {nr}");
        let mut c = MysqlTime::default();
        let mut w = 0;
        let i = int_to_datetime(nr, &mut c, flags, &mut w);
        show("id", &c);
        print!(" {i} {w}");
        w = 0;
        let rc = lldiv_t_to_datetime(lld, &mut c, flags, &mut w);
        show("ld", &c);
        print!(" {} {w}", rc as i32);
        w = 0;
        show_val("idd", int_to_date(nr, flags, &mut w).and_then(date));
        print!(" {w}");
        if r.flip() {
            nr %= 9000000;
            lld.quot = nr;
        }
        w = 0;
        let rc = int_to_time(nr, &mut c, &mut w);
        show("it", &c);
        print!(" {} {w}", rc as i32);
        w = 0;
        let rc = lldiv_t_to_time(lld, &mut c, &mut w, truncate);
        show("lt", &c);
        print!(" {} {w}", rc as i32);
        let mut t = if r.below(3) != 0 {
            r.below(2200000000) as i64 - 100000000
        } else {
            ATS[r.below(10) as usize].0 + r.below(7) as i64 - 3
        };
        if r.below(4) == 0 {
            t = LEAPS[r.below(5) as usize].0 + r.below(5) as i64 - 2;
        }
        show("off", &sec_to_TIME(t, (r.below(1700) as i64 - 850) * 60));
        show("db", &zone.gmt_sec_to_TIME(t));
        let mut tv = MyTimeval {
            tv_sec: t,
            tv_usec: r.below(1000000) as i64,
        };
        let rc = my_timeval_round(&mut tv, dec);
        let mut buf = [0; 40];
        let len = my_timeval_to_str(&tv, &mut buf, dec);
        print!("\ttv {} {}", String::from_utf8_lossy(&buf[..len]), rc as i32);
        if tv.tv_sec >= 0 {
            let mut bin = [0; 8];
            my_timestamp_to_binary(&tv, &mut bin, dec);
            let back = my_timestamp_from_binary(&bin, dec);
            print!(
                " {} {} {}",
                hex(&bin[..4 + fraction_bytes(dec)]),
                back.tv_sec,
                back.tv_usec
            );
        }
        let period = r.below(1000000);
        println!(
            "\tper {} {} {}",
            valid_period(period as i64) as i32,
            convert_period_to_month(period),
            convert_month_to_period(period)
        );
    }
}
