// Copyright (c) 2004, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/tztime.cc, sql/time_zone_common.cc and sql/tzfile.h. The arithmetic of zones in it was in the public domain
// (ftp://elsie.nci.nih.gov/pub).

//! Time zones, except reading them from the tables `mysql.time_zone…`, which a [`Loader`] does.

use crate::my_systime::localtime_r;
use crate::my_time::*;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock, RwLock};

const EPOCH_YEAR: i64 = 1970;
const MON_STARTS: [[i64; 12]; 2] = [
    [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334],
    [0, 31, 60, 91, 121, 152, 182, 213, 244, 274, 305, 335],
];
/// The most transitions, local time types and leap seconds a zone may have.
pub const TZ_MAX_TIMES: usize = 370;
pub const TZ_MAX_TYPES: usize = 20;
pub const TZ_MAX_LEAPS: usize = 50;
const TZ_MAX_REV_RANGES: usize = TZ_MAX_TIMES + TZ_MAX_LEAPS + 2;

fn isleap(y: i64) -> bool {
    y % 4 == 0 && (y % 100 != 0 || y % 400 == 0)
}

fn leaps_thru_end_of(y: i64) -> i64 {
    y / 4 - y / 100 + y / 400
}

/// The datetime of `t` seconds since 1970 UTC, `offset` seconds east of UTC.
pub fn sec_to_TIME(t: i64, offset: i64) -> MysqlTime {
    let rem = t % SECONDS_IN_24H + offset;
    let mut days = t / SECONDS_IN_24H + rem.div_euclid(SECONDS_IN_24H);
    let rem = rem.rem_euclid(SECONDS_IN_24H) as u32;
    let mut y = EPOCH_YEAR;
    while days < 0 || days >= 365 + isleap(y) as i64 {
        let newy = y + days / 365 - (days < 0) as i64;
        days -= (newy - y) * 365 + leaps_thru_end_of(newy - 1) - leaps_thru_end_of(y - 1);
        y = newy;
    }
    let starts = &MON_STARTS[isleap(y) as usize];
    let month = starts.partition_point(|&start| start <= days);
    MysqlTime::datetime(
        y as u32,
        month as u32,
        (days - starts[month - 1]) as u32 + 1,
        rem / 3600,
        rem % 3600 / 60,
        rem % 60,
        0,
    )
}

/// Seconds since 1970 of a datetime, its time zone ignored. For month 0 MySQL reads the number before those of
/// the year, which is 334 or 0.
fn sec_since_epoch(year: u32, mon: u32, mday: i64, hour: u32, min: u32, sec: u32) -> i64 {
    let year = year as i64;
    let days = (year - EPOCH_YEAR) * 365 + leaps_thru_end_of(year - 1) - leaps_thru_end_of(EPOCH_YEAR - 1)
        + match (mon.checked_sub(1), isleap(year)) {
            (Some(month), leap) => MON_STARTS[leap as usize][month as usize],
            (None, true) => MON_STARTS[0][11],
            (None, false) => 0,
        }
        + mday
        - 1;
    ((days * 24 + hour as i64) * 60 + min as i64) * 60 + sec as i64
}

fn sec_since_epoch_TIME(t: &MysqlTime) -> i64 {
    sec_since_epoch(t.year, t.month, t.day as i64, t.hour, t.minute, t.second)
}

/// `TRAN_TYPE_INFO`: a local time type, such as summer time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TranTypeInfo {
    /// Seconds east of UTC.
    pub gmtoff: i64,
    pub is_dst: bool,
}

/// `LS_INFO`: from `trans` on, `corr` seconds of leap are reckoned in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LsInfo {
    pub trans: i64,
    pub corr: i64,
}

/// `REVT_INFO`: a range of local time and its offset, or a gap in spring.
#[derive(Clone, Copy, Debug)]
struct RevtInfo {
    offset: i64,
    is_gap: bool,
}

/// `TIME_ZONE_INFO`
#[derive(Clone, Debug)]
pub struct TimeZoneInfo {
    /// When the local time changes, and to which type.
    ats: Vec<i64>,
    types: Vec<u8>,
    ttis: Vec<TranTypeInfo>,
    lsis: Vec<LsInfo>,
    /// Starts of the ranges of local time, and behind them the end of the last.
    revts: Vec<i64>,
    revtis: Vec<RevtInfo>,
    /// The type of the times before the first transition.
    fallback_tti: TranTypeInfo,
}

impl TimeZoneInfo {
    /// `prepare_tz_info`: `transitions` are (time, number of the type), in order. `None` if there are too many ranges, or no type.
    pub fn new(transitions: &[(i64, u8)], ttis: Vec<TranTypeInfo>, lsis: Vec<LsInfo>) -> Option<TimeZoneInfo> {
        let (ats, types): (Vec<i64>, Vec<u8>) = transitions.iter().copied().unzip();
        if types.iter().any(|&t| t as usize >= ttis.len()) {
            return None;
        }
        // The first type that is not summer time, if there is one.
        let fallback_tti = *ttis.iter().find(|t| !t.is_dst).or(ttis.first())?;
        let mut revts = Vec::new();
        let mut revtis: Vec<RevtInfo> = Vec::new();
        let mut cur_t = i64::MIN;
        let mut end_l = 0;
        let mut cur_max_seen_l = i64::MIN;
        let mut cur_offset = fallback_tti.gmtoff;
        let mut cur_corr = 0;
        let (mut next_trans, mut next_leap) = (0, 0);
        if ats.first() == Some(&cur_t) {
            cur_offset = ttis[types[0] as usize].gmtoff;
            next_trans = 1;
        }
        while revtis.len() < TZ_MAX_REV_RANGES - 1 {
            let offset = cur_offset - cur_corr;
            if offset < 0 {
                cur_t = cur_t.max(i64::MIN - offset);
            }
            let cur_l = cur_t + offset;
            // The last moment before the type or the correction changes.
            let mut end_t = i64::min(
                ats.get(next_trans).map_or(i64::MAX, |t| t - 1),
                lsis.get(next_leap).map_or(i64::MAX, |l| l.trans - 1),
            );
            if offset > 0 {
                end_t = end_t.min(i64::MAX - offset);
            }
            end_l = end_t + offset;
            if end_l > cur_max_seen_l {
                if cur_max_seen_l == i64::MIN {
                    revts.push(cur_l);
                } else {
                    if cur_l > cur_max_seen_l + 1 {
                        revts.push(cur_max_seen_l + 1);
                        let offset = revtis[revtis.len() - 1].offset;
                        revtis.push(RevtInfo { offset, is_gap: true });
                        if revtis.len() == TZ_MAX_TIMES + TZ_MAX_LEAPS + 1 {
                            break;
                        }
                        cur_max_seen_l = cur_l - 1;
                    }
                    revts.push(cur_max_seen_l + 1);
                }
                revtis.push(RevtInfo { offset, is_gap: false });
                cur_max_seen_l = end_l;
            }
            if end_t == i64::MAX || (offset > 0 && end_t >= i64::MAX - offset) {
                break;
            }
            cur_t = end_t + 1;
            if ats.get(next_trans) == Some(&cur_t) {
                cur_offset = ttis[types[next_trans] as usize].gmtoff;
                next_trans += 1;
            }
            if let Some(l) = lsis.get(next_leap).filter(|l| l.trans == cur_t) {
                cur_corr = l.corr;
                next_leap += 1;
            }
        }
        if revtis.len() == TZ_MAX_REV_RANGES - 1 {
            return None;
        }
        revts.push(end_l);
        Some(TimeZoneInfo {
            ats,
            types,
            ttis,
            lsis,
            revts,
            revtis,
            fallback_tti,
        })
    }

    /// Where the ranges of local time begin, and where the last ends.
    pub fn range_starts(&self) -> &[i64] {
        &self.revts
    }

    fn gmt_sec_to_TIME(&self, sec_in_utc: i64) -> MysqlTime {
        let tti = match self.ats.partition_point(|&t| t <= sec_in_utc) {
            0 => self.fallback_tti,
            n => self.ttis[self.types[n - 1] as usize],
        };
        let mut corr = 0;
        let mut hit = 0;
        if let Some(mut i) = self.lsis.iter().rposition(|l| sec_in_utc >= l.trans) {
            let l = self.lsis[i];
            let before = |i: usize| i.checked_sub(1).map(|i| self.lsis[i]);
            corr = l.corr;
            if sec_in_utc == l.trans && l.corr > before(i).map_or(0, |b| b.corr) {
                hit = 1;
                while before(i).is_some_and(|b| self.lsis[i].trans == b.trans + 1 && self.lsis[i].corr == b.corr + 1) {
                    hit += 1;
                    i -= 1;
                }
            }
        }
        let mut t = sec_to_TIME(sec_in_utc, tti.gmtoff - corr);
        t.second += hit;
        t
    }

    /// The first of two possible times, the end of a gap for a time in it.
    fn TIME_to_gmt_sec(&self, t: &MysqlTime) -> (i64, bool) {
        if !(MYTIME_MIN_YEAR..=MYTIME_MAX_YEAR).contains(&t.year) {
            return (0, false);
        }
        // A leap second is added behind.
        let saved_seconds = if t.second < 60 { 0 } else { t.second as i64 };
        let second = if saved_seconds != 0 { 0 } else { t.second };
        let local_t = sec_since_epoch(t.year, t.month, t.day as i64, t.hour, t.minute, second);
        if local_t < self.revts[0] || local_t > self.revts[self.revtis.len()] {
            return (0, false);
        }
        let i = self.revts[..self.revtis.len()].partition_point(|&start| start <= local_t) - 1;
        let RevtInfo { offset, is_gap } = self.revtis[i];
        let start = if is_gap { self.revts[i] } else { local_t };
        let result = start + saved_seconds - offset;
        (
            if is_time_t_valid_for_timestamp(result) {
                result
            } else {
                0
            },
            is_gap,
        )
    }
}

/// `Time_zone` and its subclasses.
#[derive(Clone, Debug)]
pub enum TimeZone {
    /// That of the operating system.
    System,
    /// Only for reckoning seconds into UTC.
    Utc,
    /// Seconds east of UTC.
    Offset(i64),
    /// One of the tables, by its name there.
    Db(Box<[u8]>, TimeZoneInfo),
}

/// `my_tz_OFFSET0`
pub const MY_TZ_OFFSET0: TimeZone = TimeZone::Offset(0);

impl TimeZone {
    /// Seconds since 1970 of a datetime in this zone (or in its own, if it has one); 0 if there are none. True if it lies in a gap.
    pub fn TIME_to_gmt_sec(&self, t: &MysqlTime) -> (i64, bool) {
        let displaced = t.time_type == TimestampType::DatetimeTz;
        match self {
            TimeZone::Utc => (sec_since_epoch_TIME(t), false),
            TimeZone::Offset(offset) => {
                if !(MYTIME_MIN_YEAR..=MYTIME_MAX_YEAR).contains(&t.year) {
                    return (0, false);
                }
                let offset = if displaced {
                    t.time_zone_displacement as i64
                } else {
                    *offset
                };
                let sec = sec_since_epoch_TIME(t) - offset;
                (if is_time_t_valid_for_timestamp(sec) { sec } else { 0 }, false)
            }
            _ if displaced => (sec_since_epoch_TIME(t) - t.time_zone_displacement as i64, false),
            TimeZone::System => my_system_gmt_sec(t),
            TimeZone::Db(_, info) => info.TIME_to_gmt_sec(t),
        }
    }

    /// The datetime of a number of seconds since 1970. A leap second is not shown.
    pub fn gmt_sec_to_TIME(&self, t: i64) -> MysqlTime {
        let mut result = match self {
            TimeZone::Offset(offset) => return sec_to_TIME(t, *offset),
            TimeZone::Utc => {
                let result = sec_to_TIME(t, 0);
                // MySQL takes gmtime_r(), whose years begin at 1900, and gives zeros for those before.
                if result.year as i32 <= 1900 {
                    return MysqlTime::ZERO_DATETIME;
                }
                MysqlTime {
                    year: result.year % 10000,
                    ..result
                }
            }
            TimeZone::System => {
                let tm = localtime_r(t);
                if tm.year <= 0 {
                    return MysqlTime::ZERO_DATETIME;
                }
                let mut result = MysqlTime::ZERO_DATETIME;
                localtime_to_TIME(&mut result, &tm);
                result
            }
            TimeZone::Db(_, info) => info.gmt_sec_to_TIME(t),
        };
        if result.second >= 60 {
            result.second = 59;
        }
        result
    }

    pub fn timeval_to_TIME(&self, tv: MyTimeval) -> MysqlTime {
        MysqlTime {
            second_part: tv.tv_usec as u32,
            ..self.gmt_sec_to_TIME(tv.tv_sec)
        }
    }

    pub fn get_name(&self) -> Vec<u8> {
        match self {
            TimeZone::System => b"SYSTEM".to_vec(),
            TimeZone::Utc => b"UTC".to_vec(),
            TimeZone::Offset(offset) => {
                let sign = if *offset >= 0 { '+' } else { '-' };
                let minutes = offset.unsigned_abs() / 60;
                format!("{sign}{:02}:{:02}", minutes / 60, minutes % 60).into_bytes()
            }
            TimeZone::Db(name, _) => name.to_vec(),
        }
    }
}

/// `convert_time_zone_displacement`: reckons a datetime with a zone of its own into `tz`; others stay. The error is the text of the value that
/// cannot be converted, for `ER_TRUNCATED_WRONG_VALUE` ("temporal").
pub fn convert_time_zone_displacement(tz: &TimeZone, t: &mut MysqlTime) -> Result<(), Vec<u8>> {
    if t.time_type != TimestampType::DatetimeTz {
        return Ok(());
    }
    let text = |t: &MysqlTime| {
        let mut buf = [0; MAX_DATE_STRING_REP_LENGTH];
        let len = my_datetime_to_str(t, &mut buf, 0);
        buf[..len].to_vec()
    };
    if t.month < 1 || t.day < 1 {
        return Err(text(t));
    }
    let out = MysqlTime {
        second_part: t.second_part,
        ..tz.gmt_sec_to_TIME(sec_since_epoch_TIME(t) - t.time_zone_displacement as i64)
    };
    if check_datetime_range(&out) {
        return Err(text(&out));
    }
    *t = out;
    Ok(())
}

/// Reads `+10:00` as seconds, from -13:59 to +14:00.
pub fn str_to_offset(s: &[u8]) -> Option<i64> {
    let (sign, rest) = s.split_first()?;
    if s.len() < 4 || !matches!(sign, b'+' | b'-') {
        return None;
    }
    let colon = rest.iter().position(|&b| b == b':')?;
    let number = |digits: &[u8]| {
        digits.iter().try_fold(0u64, |n, d| {
            d.is_ascii_digit()
                .then(|| n.saturating_mul(10).saturating_add((d - b'0') as u64))
        })
    };
    let (hours, minutes) = (number(&rest[..colon])?, number(&rest[colon + 1..])?);
    if colon + 1 == rest.len() || minutes > 59 || hours > 14 {
        return None;
    }
    let offset = (hours * 60 + minutes) as i64 * 60;
    let offset = if *sign == b'-' { -offset } else { offset };
    (offset > -MAX_TIME_ZONE_HOURS * 3600 && offset <= MAX_TIME_ZONE_HOURS * 3600).then_some(offset)
}

/// `tz_names`: the zones that have been read from the tables, by their names in small letters.
static TZ_NAMES: RwLock<Option<HashMap<Vec<u8>, Arc<TimeZone>>>> = RwLock::new(None);

/// Who reads a zone from the tables.
pub type Loader = fn(&[u8]) -> Option<TimeZoneInfo>;
static LOADER: OnceLock<Loader> = OnceLock::new();

pub fn set_loader(loader: Loader) {
    let _ = LOADER.set(loader);
}

/// `my_tz_find`: `SYSTEM`, an offset, or a zone of the tables.
pub fn my_tz_find(name: &[u8]) -> Option<Arc<TimeZone>> {
    if let Some(offset) = str_to_offset(name) {
        return Some(Arc::new(TimeZone::Offset(offset)));
    }
    if name.eq_ignore_ascii_case(b"SYSTEM") {
        return Some(Arc::new(TimeZone::System));
    }
    if name.is_empty() {
        return None;
    }
    let key = name.to_ascii_lowercase();
    let known = TZ_NAMES.read().unwrap_or_else(|e| e.into_inner());
    if let Some(tz) = known.as_ref().and_then(|names| names.get(&key)) {
        return Some(tz.clone());
    }
    drop(known);
    let info = LOADER.get()?(name)?;
    let mut names = TZ_NAMES.write().unwrap_or_else(|e| e.into_inner());
    let new = || Arc::new(TimeZone::Db(name.into(), info));
    Some(names.get_or_insert_default().entry(key).or_insert_with(new).clone())
}
