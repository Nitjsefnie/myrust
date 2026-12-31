//! For the tests and the tool that read tables MySQL wrote: a table's definition from its SDI, and values as text in
//! the form of MySQL's `SELECT`.
#![allow(dead_code)]

pub mod engine;
pub mod pages;
pub mod rows;
pub mod tree;

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fmt::Write;

use innodb::data0data::*;
use innodb::data0type::*;
use innodb::dict0dict::*;
use innodb::dict0mem::*;
use innodb::mach0data::*;
use innodb::rem0cmp::*;
use innodb::rem0rec::*;
use innodb::row0row::*;

#[derive(Clone, Debug)]
pub enum Json {
    Null,
    Bool(bool),
    Num(String),
    Str(String),
    Arr(Vec<Json>),
    Obj(BTreeMap<String, Json>),
}

impl Json {
    pub fn parse(s: &[u8]) -> Json {
        let mut i = 0;
        Self::value(s, &mut i)
    }

    fn ws(s: &[u8], i: &mut usize) -> u8 {
        while s[*i].is_ascii_whitespace() || matches!(s[*i], b',' | b':') {
            *i += 1;
        }
        s[*i]
    }

    fn value(s: &[u8], i: &mut usize) -> Json {
        match Self::ws(s, i) {
            b'{' => {
                *i += 1;
                let mut m = BTreeMap::new();
                while Self::ws(s, i) != b'}' {
                    let Json::Str(k) = Self::value(s, i) else { panic!("key") };
                    m.insert(k, Self::value(s, i));
                }
                *i += 1;
                Json::Obj(m)
            }
            b'[' => {
                *i += 1;
                let mut v = Vec::new();
                while Self::ws(s, i) != b']' {
                    v.push(Self::value(s, i));
                }
                *i += 1;
                Json::Arr(v)
            }
            b'"' => {
                *i += 1;
                let mut v = Vec::new();
                while s[*i] != b'"' {
                    if s[*i] == b'\\' {
                        *i += 1;
                        let c = match s[*i] {
                            b'n' => b'\n',
                            b't' => b'\t',
                            b'r' => b'\r',
                            b'u' => {
                                *i += 4;
                                u8::from_str_radix(std::str::from_utf8(&s[*i - 1..=*i]).unwrap(), 16).unwrap()
                            }
                            c => c,
                        };
                        v.push(c);
                    } else {
                        v.push(s[*i]);
                    }
                    *i += 1;
                }
                *i += 1;
                Json::Str(String::from_utf8_lossy(&v).into_owned())
            }
            _ => {
                let start = *i;
                while !matches!(s[*i], b',' | b'}' | b']') && !s[*i].is_ascii_whitespace() {
                    *i += 1;
                }
                match std::str::from_utf8(&s[start..*i]).unwrap() {
                    "null" => Json::Null,
                    "true" => Json::Bool(true),
                    "false" => Json::Bool(false),
                    n => Json::Num(n.into()),
                }
            }
        }
    }

    pub fn get(&self, k: &str) -> &Json {
        match self {
            Json::Obj(m) => m.get(k).unwrap_or(&Json::Null),
            _ => &Json::Null,
        }
    }

    pub fn arr(&self) -> &[Json] {
        if let Json::Arr(a) = self { a } else { &[] }
    }

    pub fn str(&self) -> &str {
        if let Json::Str(s) = self { s } else { "" }
    }

    pub fn num(&self) -> u64 {
        if let Json::Num(s) = self { s.parse().unwrap() } else { 0 }
    }

    pub fn bool(&self) -> bool {
        matches!(self, Json::Bool(true))
    }
}

/// `key=value;…` of `options` and `se_private_data`
fn props(s: &str) -> BTreeMap<&str, &str> {
    s.split(';').filter_map(|p| p.split_once('=')).collect()
}

/// Widths of characters by collation number; comparison is not needed to read.
struct Widths;

impl Charsets for Widths {
    fn cset_width(&self, coll: u32) -> (u8, u8) {
        match coll {
            45 | 46 | 224..=247 | 255..=323 => (1, 4),
            33 | 76 | 83 | 192..=223 => (1, 3),
            1 | 84 | 13 | 88 | 19 | 85 | 24 | 86 | 28 | 87 | 95 | 96 => (1, 2),
            12 | 91 | 97 | 98 => (1, 3),
            35 | 90 | 128..=151 => (2, 2),
            54..=56 | 62 | 101..=124 => (2, 4),
            60 | 61 | 160..=183 => (4, 4),
            248..=250 => (1, 4),
            _ => (1, 1),
        }
    }
    fn compare(&self, _: u32, a: &[u8], b: &[u8]) -> Ordering {
        a.cmp(b)
    }
    fn at_most_n_mbchars(&self, _: u32, _: usize, n: usize, s: &[u8]) -> usize {
        n.min(s.len())
    }
}

/// How to print a column
#[derive(Clone, Debug)]
pub struct Show {
    pub name: String,
    /// `dd::enum_column_types`
    pub typ: u64,
    pub unsigned: bool,
    pub precision: usize,
    pub scale: usize,
    pub fsp: usize,
    /// 0: not text
    pub mbminlen: u8,
    pub elements: Vec<String>,
}

pub struct TableInfo {
    pub table: dict_table_t,
    /// Of all columns: user, system, dropped, then virtual ones
    pub show: Vec<Show>,
    pub v_show: Vec<Show>,
}

/// What `dd_fill_dict_table()` does, from the SDI document of a table. `None` for what is no InnoDB table.
pub fn table_from_sdi(json: &[u8], space: u32) -> Option<TableInfo> {
    charsets_init(Box::new(Widths));
    let doc = Json::parse(json);
    let t = doc.get("dd_object");
    if doc.get("dd_object_type").str() != "Table" || t.get("engine").str() != "InnoDB" {
        return None;
    }
    let row_format = t.get("row_format").num();
    let mut flags = if row_format == 4 { 0 } else { DICT_TF_COMPACT };
    if matches!(row_format, 2 | 3) {
        flags |= 1 << DICT_TF_POS_ATOMIC_BLOBS;
    }
    let name = format!("{}/{}", t.get("schema_ref").str(), t.get("name").str());
    let mut def = dict_table_def {
        id: t.get("se_private_id").num(),
        name,
        space,
        flags,
        ..Default::default()
    };
    let (mut show, mut v_show) = (Vec::new(), Vec::new());
    let (mut dropped, mut sys_pos) = (Vec::new(), BTreeMap::new());
    // Position in the document to (column number, virtual)
    let mut pos = Vec::new();
    for c in t.get("columns").arr() {
        let p = props(c.get("se_private_data").str());
        let num = |k: &str| p.get(k).map(|v| v.parse::<u32>().unwrap());
        let name = c.get("name").str();
        if matches!(name, "DB_ROW_ID" | "DB_TRX_ID" | "DB_ROLL_PTR") {
            sys_pos.insert(name.to_string(), num("physical_pos"));
            pos.push((usize::MAX, false));
            continue;
        }
        let (typ, s) = column_type(c);
        let mut col = dict_col_t::new(name, typ);
        col.phy_pos = num("physical_pos");
        col.version_added = num("version_added").map_or(INVALID_ROW_VERSION, |v| v as u16);
        col.version_dropped = num("version_dropped").map_or(INVALID_ROW_VERSION, |v| v as u16);
        if p.contains_key("default_null") {
            col.instant_default = Some(None);
        } else if let Some(d) = p.get("default") {
            col.instant_default = Some(Some(unhex(d).into()));
        }
        if c.get("is_virtual").bool() {
            pos.push((def.v_cols.len(), true));
            def.v_cols.push(col);
            v_show.push(s);
        } else if col.is_instant_dropped() {
            pos.push((usize::MAX, false));
            dropped.push((col, s));
        } else {
            pos.push((def.cols.len(), false));
            def.cols.push(col);
            show.push(s);
        }
    }
    let all = || def.cols.iter().chain(dropped.iter().map(|d| &d.0));
    def.current_row_version = all()
        .flat_map(|c| [c.version_added, c.version_dropped])
        .filter(|v| *v != INVALID_ROW_VERSION)
        .max()
        .unwrap_or(0);
    let initial_col_count = all().filter(|c| !c.is_instant_added()).count();
    let total_col_count = all().count();
    def.initial_col_count = initial_col_count;
    def.total_col_count = total_col_count;
    def.current_col_count = def.cols.len();
    dict_table_add_system_columns(&mut def);
    for (i, sys) in ["DB_ROW_ID", "DB_TRX_ID", "DB_ROLL_PTR"].iter().enumerate() {
        let n = def.sys_col_no(i as u32);
        def.cols[n].phy_pos = sys_pos.get(*sys).copied().flatten();
        show.push(Show {
            name: sys.to_string(),
            typ: 0,
            ..show[0].clone()
        });
    }
    def.n_instant_cols = def.n_cols;
    for (c, s) in dropped {
        def.cols.push(c);
        show.push(s);
    }
    let mut specs = Vec::new();
    for ix in t.get("indexes").arr() {
        let p = props(ix.get("se_private_data").str());
        let typ = match ix.get("type").num() {
            1 | 2 => DICT_UNIQUE,
            3 => 0,
            4 => continue,
            _ => DICT_SPATIAL,
        };
        let mut key = Vec::new();
        let mut row_id = false;
        for e in ix.get("elements").arr() {
            let opx = e.get("column_opx").num() as usize;
            let (n, is_virtual) = pos[opx];
            if e.get("hidden").bool() {
                row_id |= key.is_empty() && t.get("columns").arr()[opx].get("name").str() == "DB_ROW_ID";
                continue;
            }
            let len = e.get("length").num() as u32;
            let col = if is_virtual { &def.v_cols[n] } else { &def.cols[n] };
            let whole = !dtype_is_string_type(col.typ.mtype) || col.typ.mtype != DATA_BLOB && len >= col.typ.len;
            key.push((n, is_virtual, if whole { 0 } else { len }, e.get("order").num() != 3));
        }
        let first = specs.is_empty();
        specs.push(IndexSpec {
            id: p.get("id")?.parse().unwrap(),
            name: if row_id {
                innobase_index_reserve_name.into()
            } else {
                ix.get("name").str().into()
            },
            typ: match (first, row_id) {
                (true, true) => DICT_CLUSTERED,
                (true, false) => DICT_CLUSTERED | DICT_UNIQUE,
                _ => typ,
            },
            space,
            page: p.get("root")?.parse().unwrap(),
            key,
        });
    }
    Some(TableInfo {
        table: dict_table_build(def, &specs),
        show,
        v_show,
    })
}

/// `get_innobase_type_from_mysql_type()` and the lengths of `Field::pack_length()`
fn column_type(c: &Json) -> (dtype_t, Show) {
    let typ = c.get("type").num();
    let coll = c.get("collation_id").num() as u32;
    let chars = c.get("char_length").num() as u32;
    let unsigned = c.get("is_unsigned").bool();
    let fsp = c.get("datetime_precision").num() as u32;
    let (precision, scale) = (
        c.get("numeric_precision").num() as usize,
        c.get("numeric_scale").num() as usize,
    );
    let elements: Vec<_> = c
        .get("elements")
        .arr()
        .iter()
        .map(|e| unbase64(e.get("name").str()))
        .collect();
    let frac = fsp.div_ceil(2);
    let bin = coll == 63;
    let (mut unsign, mut long_vc) = (unsigned, false);
    let mut binary = true;
    // (main type, length, enum_field_types)
    let (mtype, len, mysql) = match typ {
        2 => (DATA_INT, 1, 1),
        3 => (DATA_INT, 2, 2),
        4 => (DATA_INT, 4, 3),
        5 => (DATA_FLOAT, 4, 4),
        6 => (DATA_DOUBLE, 8, 5),
        9 => (DATA_INT, 8, 8),
        10 => (DATA_INT, 3, 9),
        14 => (DATA_INT, 1, 13),
        15 => (DATA_INT, 3, 10),
        18 => (DATA_FIXBINARY, 4 + frac, 7),
        19 => (DATA_FIXBINARY, 5 + frac, 12),
        20 => (DATA_FIXBINARY, 3 + frac, 11),
        21 => (DATA_FIXBINARY, decimal_bin_size(precision, scale) as u32, 246),
        17 => (DATA_FIXBINARY, chars.div_ceil(8), 16),
        22 | 23 => {
            unsign = true;
            binary = false;
            let n = elements.len();
            let set = match n.div_ceil(8) {
                0..=4 => n.div_ceil(8),
                _ => 8,
            };
            (
                DATA_INT,
                if typ == 23 { set } else { 1 + (n > 255) as usize } as u32,
                254,
            )
        }
        16 => {
            long_vc = chars > 255;
            binary = bin;
            (
                if bin {
                    DATA_BINARY
                } else if coll == 8 {
                    DATA_VARCHAR
                } else {
                    DATA_VARMYSQL
                },
                chars,
                15,
            )
        }
        29 => {
            binary = bin;
            (
                if bin {
                    DATA_FIXBINARY
                } else if coll == 8 {
                    DATA_CHAR
                } else {
                    DATA_MYSQL
                },
                chars,
                254,
            )
        }
        30 => (DATA_GEOMETRY, 12, 255),
        24 | 25 | 26 | 27 | 31 | 32 => {
            binary = bin;
            (DATA_BLOB, [9, 11, 12, 10, 0, 0, 0, 12, 12][typ as usize - 24], 252)
        }
        _ => panic!("type {typ}"),
    };
    let mut prtype = mysql;
    prtype |= if c.get("is_nullable").bool() { 0 } else { DATA_NOT_NULL };
    prtype |= if unsign { DATA_UNSIGNED } else { 0 };
    prtype |= if binary { DATA_BINARY_TYPE } else { 0 };
    prtype |= if long_vc { DATA_LONG_TRUE_VARCHAR } else { 0 };
    prtype |= if c.get("is_virtual").bool() { DATA_VIRTUAL } else { 0 };
    if dtype_is_string_type(mtype) {
        prtype = dtype_form_prtype(prtype, coll);
    }
    let text = matches!(typ, 16 | 29 | 24..=27) && !bin;
    let show = Show {
        name: c.get("name").str().into(),
        typ,
        unsigned,
        precision,
        scale,
        fsp: fsp as usize,
        mbminlen: if text { charsets().cset_width(coll).0 } else { 0 },
        elements,
    };
    (dtype_t::new(mtype, prtype, len), show)
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len() / 2)
        .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap())
        .collect()
}

fn unbase64(s: &str) -> String {
    let abc = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let (mut acc, mut bits, mut out) = (0u32, 0, Vec::new());
    for c in s.bytes().filter(|c| *c != b'=') {
        acc = acc << 6 | abc.iter().position(|a| *a == c).unwrap() as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

const DIG2BYTES: [usize; 10] = [0, 1, 1, 2, 2, 3, 3, 4, 4, 4];

fn decimal_bin_size(precision: usize, scale: usize) -> usize {
    let int = precision - scale;
    int / 9 * 4 + DIG2BYTES[int % 9] + scale / 9 * 4 + DIG2BYTES[scale % 9]
}

fn be(b: &[u8]) -> u64 {
    b.iter().fold(0, |a, x| a << 8 | *x as u64)
}

fn decimal(v: &[u8], precision: usize, scale: usize) -> String {
    let neg = v[0] & 0x80 == 0;
    let mut b: Vec<u8> = v.iter().map(|x| if neg { !x } else { *x }).collect();
    b[0] ^= 0x80;
    let int = precision - scale;
    let mut o = 0;
    let mut take = |digits: usize| {
        let n = DIG2BYTES[digits];
        o += n;
        if digits == 0 {
            String::new()
        } else {
            format!("{:0digits$}", be(&b[o - n..o]))
        }
    };
    let mut s = take(int % 9);
    (0..int / 9).for_each(|_| s += &take(9));
    let mut f = String::new();
    (0..scale / 9).for_each(|_| f += &take(9));
    f += &take(scale % 9);
    let s = s.trim_start_matches('0');
    let s = if s.is_empty() { "0" } else { s };
    let sign = if neg { "-" } else { "" };
    if scale == 0 {
        format!("{sign}{s}")
    } else {
        format!("{sign}{s}.{f}")
    }
}

fn fraction(b: &[u8], fsp: usize) -> String {
    if fsp == 0 {
        return String::new();
    }
    let digits = 2 * b.len();
    format!(".{}", &format!("{:0digits$}", be(b))[..fsp])
}

/// One value as MySQL prints it; what is not text as `0x…`, a timestamp in UTC.
pub fn text(s: &Show, v: &[u8]) -> String {
    match s.typ {
        2..=4 | 9 | 10 | 14 | 15 | 22 | 23 => {
            let n = be(v);
            let bits = 8 * v.len() as u32;
            match s.typ {
                14 => return if n == 0 { "0000".into() } else { (1900 + n).to_string() },
                15 => {
                    // NEWDATE is stored as a signed number.
                    let n = if s.unsigned { n } else { n ^ 1 << 23 };
                    return format!("{:04}-{:02}-{:02}", n >> 9, n >> 5 & 15, n & 31);
                }
                22 | 23 => return n.to_string(),
                _ if s.unsigned => return n.to_string(),
                _ => (),
            }
            (((n ^ 1 << (bits - 1)) << (64 - bits)) as i64 >> (64 - bits)).to_string()
        }
        5 => format!("{}", f32::from_le_bytes(v.try_into().unwrap())),
        6 => {
            let d = mach_double_read(v);
            if d.abs() >= 1e15 {
                format!("{d:e}")
            } else {
                format!("{d}")
            }
        }
        18 => {
            let t = be(&v[..4]) as i64;
            if t == 0 {
                return format!("0000-00-00 00:00:00{}", fraction(&v[4..], s.fsp));
            }
            let z = t.div_euclid(86400) + 719468;
            let era = z.div_euclid(146097);
            let doe = z.rem_euclid(146097);
            let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
            let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
            let mp = (5 * doy + 2) / 153;
            let (d, m) = (doy - (153 * mp + 2) / 5 + 1, if mp < 10 { mp + 3 } else { mp - 9 });
            let y = yoe + era * 400 + (m <= 2) as i64;
            let s2 = t.rem_euclid(86400);
            let f = fraction(&v[4..], s.fsp);
            format!(
                "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}{f}",
                s2 / 3600,
                s2 / 60 % 60,
                s2 % 60
            )
        }
        19 => {
            let n = be(&v[..5]) - (1 << 39);
            let ym = n >> 22;
            let f = fraction(&v[5..], s.fsp);
            let (d, t) = (n >> 17 & 31, n & 0x1FFFF);
            format!(
                "{:04}-{:02}-{d:02} {:02}:{:02}:{:02}{f}",
                ym / 13,
                ym % 13,
                t >> 12,
                t >> 6 & 63,
                t & 63
            )
        }
        20 => {
            let bits = 8 * v.len() as u32;
            let n = be(v) as i64 - (1i64 << (bits - 1));
            let sign = if n < 0 { "-" } else { "" };
            let b = n.unsigned_abs().to_be_bytes();
            let b = &b[8 - v.len()..];
            let n = be(&b[..3]);
            format!(
                "{sign}{:02}:{:02}:{:02}{}",
                n >> 12 & 0x3FF,
                n >> 6 & 63,
                n & 63,
                fraction(&b[3..], s.fsp)
            )
        }
        21 => decimal(v, s.precision, s.scale),
        _ if s.mbminlen == 1 => {
            // CHAR comes without its trailing spaces.
            let v = if s.typ == 29 { v.trim_ascii_end() } else { v };
            String::from_utf8(v.to_vec()).unwrap_or_else(|_| hex(v))
        }
        _ => hex(v),
    }
}

pub fn hex(v: &[u8]) -> String {
    let mut s = String::from("0x");
    v.iter().for_each(|b| write!(s, "{b:02X}").unwrap());
    s
}

/// Makes the record again from its fields: every byte must come out as MySQL wrote it, but for the bits that belong to
/// its place in the page.
pub fn rebuild(p: &[u8], rec: usize, index: &dict_index_t, offsets: &Offsets, entry: &mut dtuple_t) {
    let comp = index.table.is_comp();
    row_rec_to_index_entry(entry, p, rec, index, offsets);
    let mut buf = vec![0xAA; rec_get_converted_size(index, entry)];
    let new = rec_convert_dtuple_to_rec(&mut buf, index, entry);
    let mut old = rec_copy(p, rec, offsets);
    let origin = offsets.extra_size();
    if index.row_versions {
        let version = |b: &[u8], o: usize| {
            let set = if comp {
                rec_new_is_versioned(b, o)
            } else {
                rec_old_is_versioned(b, o)
            };
            set.then(|| {
                b[o - if comp {
                    REC_N_NEW_EXTRA_BYTES
                } else {
                    REC_N_OLD_EXTRA_BYTES
                } - 1]
            })
        };
        if version(&old, origin) != version(&buf, new) {
            return;
        }
    }
    rec_set_next_offs(&mut old, origin, false, 0);
    rec_set_heap_no(&mut old, origin, comp, 0);
    rec_set_n_owned(&mut old, origin, comp, 0);
    assert_eq!(
        hex(&old),
        hex(&buf),
        "{} {}: record at {rec}",
        index.table.name,
        index.name
    );
}
