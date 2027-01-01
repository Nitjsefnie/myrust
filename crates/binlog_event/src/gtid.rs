// Copyright (c) 2011, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, libs/mysql/gtid/{uuid,tag,tsid,gtid}.cpp, sql/rpl_gtid_set.cc, sql/rpl_gtid_misc.cc,
// sql/rpl_gtid_specification.cc.

//! Global transaction identifiers, sets of them, and values of `gtid_next`: as text and as bytes.
//!
//! MySQL numbers each source (`rpl_sidno`) and keeps the intervals in lists under that number. Here a set is ordered by the source itself, which is the
//! order of its text, and no table of numbers is shared between sets.

use std::collections::BTreeMap;
use std::fmt::{self, Display, Write};

/// `Uuid::TEXT_LENGTH`
pub const UUID_TEXT_LENGTH: usize = 36;
pub const UUID_BYTE_LENGTH: usize = 16;
/// `GNO_END`: no transaction has this number.
pub const GNO_END: i64 = i64::MAX;
const TAG_MAX_LENGTH: usize = 32;

/// The text or the bytes are no GTID, or no set of them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Malformed;

type Parsed<T> = Result<T, Malformed>;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Uuid(pub [u8; UUID_BYTE_LENGTH]);

const BYTES_PER_SECTION: [usize; 5] = [4, 2, 2, 2, 6];

impl Uuid {
    /// `Uuid::parse` of the 36 characters
    pub fn parse(text: &[u8]) -> Parsed<Uuid> {
        if text.len() != UUID_TEXT_LENGTH {
            return Err(Malformed);
        }
        let digit = |at: usize| (text[at] as char).to_digit(16).ok_or(Malformed);
        let (mut uuid, mut from, mut to) = (Uuid::default(), 0, 0);
        for (i, len) in BYTES_PER_SECTION.into_iter().enumerate() {
            if i > 0 {
                if text[from] != b'-' {
                    return Err(Malformed);
                }
                from += 1;
            }
            for _ in 0..len {
                uuid.0[to] = (digit(from)? << 4 | digit(from + 1)?) as u8;
                (from, to) = (from + 2, to + 1);
            }
        }
        Ok(uuid)
    }
}

impl Display for Uuid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut bytes = self.0.iter();
        for (i, len) in BYTES_PER_SECTION.into_iter().enumerate() {
            if i > 0 {
                f.write_char('-')?;
            }
            for byte in bytes.by_ref().take(len) {
                write!(f, "{byte:02x}")?;
            }
        }
        Ok(())
    }
}

/// A source of transactions: a server, and what it calls a part of them (`Tag`: empty, or up to 32 small letters, digits and `_`).
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Tsid {
    pub uuid: Uuid,
    pub tag: String,
}

impl Tsid {
    pub fn is_tagged(&self) -> bool {
        !self.tag.is_empty()
    }
}

impl Display for Tsid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.uuid)?;
        if self.is_tagged() {
            write!(f, ":{}", self.tag)?;
        }
        Ok(())
    }
}

/// `mysql::gtid::Gtid`
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Gtid {
    pub tsid: Tsid,
    pub gno: i64,
}

impl Display for Gtid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.tsid, self.gno)
    }
}

/// A text that is read from its start.
struct Text<'a>(&'a [u8]);

fn is_space(c: &u8) -> bool {
    c.is_ascii_whitespace() || *c == 0x0B
}

impl Text<'_> {
    fn skip_whitespace(&mut self) {
        let len = self.0.iter().take_while(|c| is_space(c)).count();
        self.0 = &self.0[len..];
    }

    fn take(&mut self, c: u8) -> bool {
        let found = self.0.first() == Some(&c);
        if found {
            self.0 = &self.0[1..];
        }
        found
    }

    fn uuid(&mut self) -> Parsed<Uuid> {
        let (id, rest) = self.0.split_at_checked(UUID_TEXT_LENGTH).ok_or(Malformed)?;
        let id = Uuid::parse(id)?;
        self.0 = rest;
        Ok(id)
    }

    /// `Tag::from_cstring`: empty when there is none, and then nothing is read.
    fn tag(&mut self) -> String {
        let mut s = Text(self.0);
        s.skip_whitespace();
        let word = |(i, c): &(usize, &u8)| c.is_ascii_alphabetic() || **c == b'_' || c.is_ascii_digit() && *i > 0;
        let len = s.0.iter().enumerate().take(TAG_MAX_LENGTH).take_while(word).count();
        let tag: String = s.0[..len].iter().map(|c| c.to_ascii_lowercase() as char).collect();
        s.0 = &s.0[len..];
        s.skip_whitespace();
        if tag.is_empty() || !matches!(s.0.first(), None | Some(b':' | b',')) {
            return String::new();
        }
        self.0 = s.0;
        tag
    }

    /// `parse_gno`, whose `my_strtoll` passes over blanks and a sign; 0 stands for no number, too.
    fn gno(&mut self) -> Parsed<i64> {
        self.skip_whitespace();
        if !self.take(b'+') && self.0.first() == Some(&b'-') {
            return Err(Malformed);
        }
        // The base 0 of `strtoll`: `0x` is hexadecimal, `0` octal.
        let base = match self.0 {
            [b'0', b'x' | b'X', rest @ ..] if rest.first().is_some_and(u8::is_ascii_hexdigit) => {
                self.0 = rest;
                16
            }
            [b'0', ..] => 8,
            _ => 10,
        };
        let mut n: i64 = 0;
        while let Some(digit) = self.0.first().and_then(|&c| (c as char).to_digit(base)) {
            let next = n.checked_mul(base.into()).and_then(|n| n.checked_add(digit.into()));
            n = next.filter(|n| *n < GNO_END).ok_or(Malformed)?;
            self.0 = &self.0[1..];
        }
        Ok(n)
    }

    fn separator(&mut self) -> Parsed<()> {
        self.skip_whitespace();
        if !self.take(b':') {
            return Err(Malformed);
        }
        self.skip_whitespace();
        Ok(())
    }
}

impl Gtid {
    /// `Gtid::parse_gtid_from_cstring`
    pub fn parse(text: &[u8]) -> Parsed<Gtid> {
        let mut s = Text(text);
        s.skip_whitespace();
        let uuid = s.uuid()?;
        s.separator()?;
        let tag = s.tag();
        if !tag.is_empty() {
            s.separator()?;
        }
        let gno = s.gno()?;
        s.skip_whitespace();
        if gno == 0 || !s.0.is_empty() {
            return Err(Malformed);
        }
        Ok(Gtid {
            tsid: Tsid { uuid, tag },
            gno,
        })
    }
}

/// `Gtid_set::Interval`: the numbers from `start` to the one before `end`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Interval {
    pub start: i64,
    pub end: i64,
}

/// `Gtid_set`. The intervals of a source are in order and do not touch each other; a source without one is not there.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GtidSet {
    sets: BTreeMap<Tsid, Vec<Interval>>,
}

/// The text of a set as `gtid_next` and the variables take it, with what stood around it.
pub struct GtidSetText {
    pub set: GtidSet,
    /// It is to be added to what is there.
    pub starts_with_plus: bool,
}

fn add_interval(list: &mut Vec<Interval>, mut new: Interval) {
    if let Some(last) = list.last_mut()
        && new.start >= last.start
    {
        // The next transaction of a server, nearly always.
        if new.start > last.end {
            list.push(new);
        } else {
            last.end = last.end.max(new.end);
        }
        return;
    }
    let from = list.partition_point(|iv| iv.end < new.start);
    let to = list.partition_point(|iv| iv.start <= new.end);
    if from < to {
        new.start = new.start.min(list[from].start);
        new.end = new.end.max(list[to - 1].end);
    }
    list.splice(from..to, [new]);
}

fn remove_interval(list: &mut Vec<Interval>, old: Interval) {
    let from = list.partition_point(|iv| iv.end <= old.start);
    let to = list.partition_point(|iv| iv.start < old.end);
    if from >= to {
        return;
    }
    let before = Interval {
        start: list[from].start,
        end: old.start,
    };
    let after = Interval {
        start: old.end,
        end: list[to - 1].end,
    };
    list.splice(from..to, [before, after].into_iter().filter(|iv| iv.start < iv.end));
}

impl GtidSet {
    pub fn is_empty(&self) -> bool {
        self.sets.is_empty()
    }

    pub fn clear(&mut self) {
        self.sets.clear();
    }

    /// Every source with its intervals, in the order of the text
    pub fn iter(&self) -> impl Iterator<Item = (&Tsid, &[Interval])> {
        self.sets.iter().map(|(tsid, list)| (tsid, list.as_slice()))
    }

    pub fn intervals(&self, tsid: &Tsid) -> &[Interval] {
        self.sets.get(tsid).map_or(&[], Vec::as_slice)
    }

    fn list(&mut self, tsid: &Tsid) -> &mut Vec<Interval> {
        if !self.sets.contains_key(tsid) {
            self.sets.insert(tsid.clone(), Vec::new());
        }
        self.sets.get_mut(tsid).expect("put there")
    }

    /// `_add_gtid`
    pub fn add_gtid(&mut self, tsid: &Tsid, gno: i64) {
        self.add_interval(
            tsid,
            Interval {
                start: gno,
                end: gno + 1,
            },
        );
    }

    /// `add_gno_interval`
    pub fn add_interval(&mut self, tsid: &Tsid, new: Interval) {
        if new.start < new.end {
            add_interval(self.list(tsid), new);
        }
    }

    pub fn remove_gtid(&mut self, tsid: &Tsid, gno: i64) {
        self.remove(
            tsid,
            &[Interval {
                start: gno,
                end: gno + 1,
            }],
        );
    }

    fn remove(&mut self, tsid: &Tsid, old: &[Interval]) {
        if let Some(list) = self.sets.get_mut(tsid) {
            old.iter().for_each(|iv| remove_interval(list, *iv));
            if list.is_empty() {
                self.sets.remove(tsid);
            }
        }
    }

    pub fn add_gtid_set(&mut self, other: &GtidSet) {
        for (tsid, list) in &other.sets {
            let own = self.list(tsid);
            list.iter().for_each(|iv| add_interval(own, *iv));
        }
    }

    pub fn remove_gtid_set(&mut self, other: &GtidSet) {
        for (tsid, list) in &other.sets {
            self.remove(tsid, list);
        }
    }

    pub fn intersection(&self, other: &GtidSet) -> GtidSet {
        let (mut rest, mut both) = (self.clone(), self.clone());
        rest.remove_gtid_set(other);
        both.remove_gtid_set(&rest);
        both
    }

    pub fn contains_gtid(&self, tsid: &Tsid, gno: i64) -> bool {
        let list = self.intervals(tsid);
        let at = list.partition_point(|iv| iv.end <= gno);
        list.get(at).is_some_and(|iv| iv.start <= gno)
    }

    /// `get_last_gno`; 0 when there is none
    pub fn get_last_gno(&self, tsid: &Tsid) -> i64 {
        self.intervals(tsid).last().map_or(0, |iv| iv.end - 1)
    }

    pub fn is_subset(&self, of: &GtidSet) -> bool {
        self.sets.iter().all(|(tsid, list)| {
            let other = of.intervals(tsid);
            list.iter().all(|iv| {
                let at = other.partition_point(|o| o.end < iv.end);
                other.get(at).is_some_and(|o| o.start <= iv.start)
            })
        })
    }

    pub fn is_intersection_nonempty(&self, other: &GtidSet) -> bool {
        self.sets.iter().any(|(tsid, list)| {
            let other = other.intervals(tsid);
            list.iter().any(|iv| {
                let at = other.partition_point(|o| o.end <= iv.start);
                other.get(at).is_some_and(|o| o.start < iv.end)
            })
        })
    }

    pub fn contains_tags(&self) -> bool {
        self.sets.keys().any(Tsid::is_tagged)
    }

    /// `get_gtid_count`, of all sources
    pub fn count(&self) -> u64 {
        let all = self.sets.values().flatten();
        all.map(|iv| (iv.end - iv.start) as u64).sum()
    }

    /// `add_gtid_text`
    pub fn parse(text: &[u8]) -> Parsed<GtidSetText> {
        let mut s = Text(text);
        s.skip_whitespace();
        let starts_with_plus = s.take(b'+');
        s.skip_whitespace();
        let mut set = GtidSet::default();
        loop {
            while s.take(b',') {
                s.skip_whitespace();
            }
            if s.0.is_empty() {
                return Ok(GtidSetText { set, starts_with_plus });
            }
            let mut tsid = Tsid {
                uuid: s.uuid()?,
                tag: String::new(),
            };
            s.skip_whitespace();
            while s.take(b':') {
                let tag = s.tag();
                s.skip_whitespace();
                if !tag.is_empty() {
                    tsid.tag = tag;
                    continue;
                }
                let start = s.gno()?;
                if start == 0 {
                    return Err(Malformed);
                }
                s.skip_whitespace();
                let mut end = start;
                if s.take(b'-') {
                    end = s.gno()?;
                    s.skip_whitespace();
                }
                set.add_interval(&tsid, Interval { start, end: end + 1 });
            }
            if !s.0.is_empty() && s.0[0] != b',' {
                return Err(Malformed);
            }
        }
    }

    /// `to_string`
    fn write(&self, f: &mut dyn Write, separator: &str) -> fmt::Result {
        let mut before: Option<&Uuid> = None;
        for (tsid, list) in &self.sets {
            if before != Some(&tsid.uuid) {
                if before.is_some() {
                    f.write_str(separator)?;
                }
                write!(f, "{}", tsid.uuid)?;
                before = Some(&tsid.uuid);
            }
            if tsid.is_tagged() {
                write!(f, ":{}", tsid.tag)?;
            }
            for iv in list {
                write!(f, ":{}", iv.start)?;
                if iv.end > iv.start + 1 {
                    write!(f, "-{}", iv.end - 1)?;
                }
            }
        }
        Ok(())
    }

    /// The text with what stands between two servers, which is `,\n` elsewhere
    pub fn to_string_with(&self, separator: &str) -> String {
        let mut text = String::new();
        let _ = self.write(&mut text, separator);
        text
    }
}

impl Display for GtidSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.write(f, ",\n")
    }
}

/// `Gtid_format`, in the highest byte of the number of sources
const FORMAT_TAGGED: u64 = 1;
const FORMAT_SHIFT: u32 = 56;

fn read_u64(bytes: &mut &[u8]) -> Parsed<u64> {
    let (n, rest) = bytes.split_first_chunk().ok_or(Malformed)?;
    *bytes = rest;
    Ok(u64::from_le_bytes(*n))
}

impl GtidSet {
    /// `encode`. Without tags those that have one are left out (`skip_tagged_gtids`).
    pub fn encode(&self, out: &mut Vec<u8>, skip_tagged_gtids: bool) {
        let tagged = !skip_tagged_gtids && self.contains_tags();
        let sets = || self.iter().filter(|(tsid, _)| tagged || !tsid.is_tagged());
        let n = sets().count() as u64;
        let n = match tagged {
            true => FORMAT_TAGGED << FORMAT_SHIFT | n << 8 | FORMAT_TAGGED,
            false => n,
        };
        out.extend(n.to_le_bytes());
        for (tsid, list) in sets() {
            out.extend(tsid.uuid.0);
            if tagged {
                encode_tag(&tsid.tag, out);
            }
            out.extend((list.len() as u64).to_le_bytes());
            for iv in list {
                out.extend(iv.start.to_le_bytes());
                out.extend(iv.end.to_le_bytes());
            }
        }
    }

    /// `add_gtid_encoding`: the bytes are read, what follows them stays.
    pub fn decode(bytes: &mut &[u8]) -> Parsed<GtidSet> {
        let n = read_u64(bytes)?;
        let format = n >> FORMAT_SHIFT;
        let n = match format {
            0 => n,
            FORMAT_TAGGED => (n & !(0xFF << FORMAT_SHIFT)) >> 8,
            _ => return Err(Malformed),
        };
        let mut set = GtidSet::default();
        for _ in 0..n {
            let (uuid, rest) = bytes.split_first_chunk().ok_or(Malformed)?;
            *bytes = rest;
            let tag = match format {
                FORMAT_TAGGED => decode_tag(bytes)?,
                _ => String::new(),
            };
            let tsid = Tsid { uuid: Uuid(*uuid), tag };
            let count = read_u64(bytes)?;
            if count > bytes.len() as u64 / 16 {
                return Err(Malformed);
            }
            let mut last = 0;
            for _ in 0..count {
                let (start, end) = (read_u64(bytes)? as i64, read_u64(bytes)? as i64);
                if start <= last || end <= start {
                    return Err(Malformed);
                }
                last = end;
                set.add_interval(&tsid, Interval { start, end });
            }
        }
        Ok(set)
    }
}

/// `Tag::encode_tag`: a length of variable size, one byte for so short a text, and the text
pub fn encode_tag(tag: &str, out: &mut Vec<u8>) {
    out.push((tag.len() as u8) << 1);
    out.extend(tag.as_bytes());
}

pub fn decode_tag(bytes: &mut &[u8]) -> Parsed<String> {
    let (&len, rest) = bytes.split_first().ok_or(Malformed)?;
    let (tag, rest) = rest.split_at_checked(usize::from(len >> 1)).ok_or(Malformed)?;
    let good = len & 1 == 0 && (tag.is_empty() || Text(tag).tag().len() == tag.len());
    *bytes = rest;
    let tag = std::str::from_utf8(tag).map_err(|_| Malformed)?;
    good.then(|| tag.to_owned()).ok_or(Malformed)
}

/// `Gtid_specification`: what `gtid_next` says
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GtidSpecification {
    /// `AUTOMATIC`, with the tag of `AUTOMATIC:tag` or an empty one
    Automatic(String),
    Anonymous,
    Assigned(Gtid),
    /// After the transaction with an assigned one; the next transaction needs a new value.
    Undefined(Gtid),
    /// A replica before the event that tells
    NotYetDetermined,
}

impl Default for GtidSpecification {
    fn default() -> Self {
        Self::Automatic(String::new())
    }
}

const AUTOMATIC: &[u8] = b"AUTOMATIC";

impl GtidSpecification {
    /// `Gtid_specification::parse`
    pub fn parse(text: &[u8]) -> Parsed<GtidSpecification> {
        if text.eq_ignore_ascii_case(AUTOMATIC) {
            return Ok(Self::Automatic(String::new()));
        }
        if text.eq_ignore_ascii_case(b"ANONYMOUS") {
            return Ok(Self::Anonymous);
        }
        if let Some((word, rest)) = text.split_at_checked(AUTOMATIC.len())
            && word.eq_ignore_ascii_case(AUTOMATIC)
        {
            let mut s = Text(rest);
            s.separator()?;
            let tag = s.tag();
            let good = !tag.is_empty() && s.0.is_empty();
            return good.then_some(Self::Automatic(tag)).ok_or(Malformed);
        }
        Gtid::parse(text).map(Self::Assigned)
    }

    pub fn is_automatic(&self) -> bool {
        matches!(self, Self::Automatic(_))
    }

    pub fn is_tagged(&self) -> bool {
        match self {
            Self::Automatic(tag) => !tag.is_empty(),
            Self::Assigned(gtid) | Self::Undefined(gtid) => gtid.tsid.is_tagged(),
            _ => false,
        }
    }
}

impl Display for GtidSpecification {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Automatic(tag) if !tag.is_empty() => write!(f, "AUTOMATIC:{tag}"),
            Self::Automatic(_) => f.write_str("AUTOMATIC"),
            Self::Anonymous => f.write_str("ANONYMOUS"),
            Self::Assigned(gtid) | Self::Undefined(gtid) => write!(f, "{gtid}"),
            Self::NotYetDetermined => f.write_str("NOT_YET_DETERMINED"),
        }
    }
}

/// `THD::owned_gtid`: what the transaction of a session will be known by.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum OwnedGtid {
    #[default]
    None,
    Anonymous,
    Gtid(Gtid),
}

impl Display for OwnedGtid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::None => Ok(()),
            Self::Anonymous => f.write_str("ANONYMOUS"),
            Self::Gtid(gtid) => write!(f, "{gtid}"),
        }
    }
}
