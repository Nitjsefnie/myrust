//! Prints pseudo-random strings in each collation with what our operations make of them; `tools/compare_collations.py` lets
//! MySQL's library do the same with the strings of each line.

use std::io::Write;

use strings::*;

struct Random(u64);

impl Random {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }

    fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[self.below(from.len() as u64) as usize]
    }
}

/// A text in ASCII in this character set
fn ascii(cs: &CharsetInfo, text: &[u8]) -> Vec<u8> {
    let mut s = Vec::new();
    for &c in text {
        let mut one = [0; 4];
        let len = cs.wc_mb(c.into(), &mut one);
        s.extend(&one[..len.max(0) as usize]);
    }
    s
}

/// Characters that some rule treats in its own way.
const SPECIAL: &[u32] = &[
    0, 9, 0x20, 0x20, 0x20, 0x25, 0x5C, 0x5F, 0xAD, 0xC4, 0xDF, 0xE4, 0xE6, 0x130, 0x131, 0x149, 0x178, 0x17F, 0x1C4,
    0x1C5, 0x1C6, 0x23F, 0x300, 0x301, 0x303, 0x308, 0x309, 0x30A, 0x323, 0x332, 0x3C2, 0x4C0, 0xE40, 0x1D79, 0x1E9E,
    0x200B, 0x2126, 0x2160, 0x2C7E, 0x3042, 0x3044, 0x304B, 0x3099, 0x309D, 0x309E, 0x30A2, 0x30AB, 0x30FC, 0x30FD,
    0x30FE, 0x3400, 0x4E00, 0x5B57, 0x9FA5, 0xAC00, 0xAC01, 0xD7A3, 0xD7AF, 0xF900, 0xFA0E, 0xFB01, 0xFDFA, 0xFDFC,
    0xFF21, 0xFF71, 0xFF9E, 0xFFFD, 0xFFFF, 0x10400, 0x10428, 0x17000, 0x18AFF, 0x1E900, 0x1E922, 0x1F600, 0x1F602,
    0x20000, 0x2A700, 0x2CEA1, 0xE0001, 0x10FFFF,
];
/// Letters of contractions in several languages.
const LETTERS: &[u8] = b"aAcCdDgGhHiIjJkKlLnNoOsStTuUyYzZ";
const RANGES: &[(u32, u32)] = &[
    (0x20, 0x7F),
    (0x80, 0x250),
    (0x250, 0x530),
    (0x600, 0x1200),
    (0x1E00, 0x2000),
    (0x3040, 0x3100),
    (0x3100, 0x3400),
    (0x4E00, 0xA000),
    (0, 0xD800),
    (0xE000, 0x10000),
    (0x10000, 0x20000),
    (0x20000, 0x110000),
];

fn text(r: &mut Random, cs: &CharsetInfo, near: &[u8]) -> Vec<u8> {
    let mut s = Vec::new();
    if r.below(3) == 0 {
        s.extend_from_slice(&near[..r.below(near.len() as u64 + 1) as usize]);
    }
    let range = r.pick(RANGES);
    for _ in 0..r.below(8) {
        let wc = match r.below(8) {
            0..=2 => r.pick(LETTERS) as u32,
            3 | 4 => r.pick(SPECIAL),
            5 => r.below(256) as u32,
            _ => range.0 + r.below((range.1 - range.0) as u64) as u32,
        };
        let mut buf = [0; 8];
        let len = cs.wc_mb(wc, &mut buf);
        if len > 0 {
            s.extend_from_slice(&buf[..len as usize]);
        }
    }
    if r.below(4) == 0 {
        s.extend(ascii(cs, &vec![b' '; r.below(12) as usize]));
    }
    // The comparison of the wide character sets is an assertion for half a character.
    if cs.mbminlen > 1 {
        s.truncate(s.len() / cs.mbminlen as usize * cs.mbminlen as usize);
    }
    if r.below(12) == 0 && !s.is_empty() {
        let at = r.below(s.len() as u64) as usize;
        s[at] = r.below(256) as u8;
    }
    s
}

fn number(r: &mut Random) -> Vec<u8> {
    let mut s = Vec::new();
    s.extend_from_slice(r.pick(&["", " ", "\t", " -", "+", "-", ""]).as_bytes());
    let style = r
        .pick(&["0123456789", "9", "0", "0123456789abcdefABCDEF", "18446744073709551615"])
        .as_bytes();
    let most = r.pick(&[4, 12, 24]);
    for i in 0..r.below(most) as usize {
        s.push(if style.len() == 20 {
            style[i % 20]
        } else {
            r.pick(style)
        });
    }
    if r.below(3) == 0 {
        s.push(b'.');
        let most = r.pick(&[3, 24]);
        for _ in 0..r.below(most) {
            s.push(b'0' + r.below(10) as u8);
        }
    }
    if r.below(4) == 0 {
        s.extend(format!("{}{}", r.pick(&["e", "E", "e+", "e-", "e--"]), r.below(25)).bytes());
    }
    if r.below(5) == 0 {
        s.extend_from_slice(r.pick(&["x", " ", "e", "e+", ".", "e99999999999999999999"]).as_bytes());
    }
    s
}

fn hex(s: &[u8]) -> String {
    s.iter().map(|b| format!("{b:02x}")).collect::<String>() + "."
}

fn main() {
    let count: u64 = std::env::args().nth(1).map_or(300, |n| n.parse().expect("a number"));
    let mut r = Random(88172645463325252);
    let out = &mut std::io::BufWriter::new(std::io::stdout().lock());
    let all: Vec<&CharsetInfo> = all_charsets().iter().collect();
    for &cs in &all {
        let id = cs.number;
        // The weights of all characters, 256 at a time.
        for page in (0..0x300).chain([0xE00, 0xE01]) {
            let mut hash = 14695981039346656037u64;
            for wc in page * 256..page * 256 + 256 {
                let (mut ch, mut weights) = ([0; 8], [0; 128]);
                let len = cs.wc_mb(wc, &mut ch).max(0) as usize;
                let n = cs.strnxfrm(&mut weights, 1, &ch[..len], 0);
                let mut letters = [ch[..len].to_vec(), ch[..len].to_vec()];
                cs.caseup(&mut letters[0]);
                cs.casedn(&mut letters[1]);
                let ctype = [cs.mb_ctype(&ch[..len]).1];
                for &b in weights[..n].iter().chain(&letters[0]).chain(&letters[1]).chain(&ctype) {
                    hash = (hash ^ b as u64).wrapping_mul(1099511628211);
                }
            }
            writeln!(out, "p {id} {page} {hash:x}").unwrap();
        }
        for _ in 0..count {
            let a = text(&mut r, cs, b"");
            let b = text(&mut r, cs, &a);
            let mut pattern = text(&mut r, cs, &a);
            for _ in 0..r.below(4) {
                let unit = cs.mbminlen as usize;
                let at = r.below(pattern.len() as u64 + 1) as usize / unit * unit;
                if at == pattern.len() || unit > 1 || pattern[at] < 0x80 {
                    let wildcard = ascii(cs, &[r.pick(b"%%_\\")]);
                    pattern.splice(at..at, wildcard);
                }
            }
            let to = r.pick(&all);
            let num = ascii(cs, &number(&mut r));
            let (len, weights, flags) = (
                r.below(60) as usize & !1,
                cs.numchars(&a) as u64 + r.below(6),
                r.below(2) as u32 * 0x80,
            );
            let (nchars, base) = (r.below(10) as usize, r.pick(&[2, 8, 10, 16, 36]));
            let (w_one, w_many) = r.pick(&[
                (b'_' as i32, b'%' as i32),
                (b'_' as i32, b'%' as i32),
                (-1, b'%' as i32),
                (b'_' as i32, -1),
            ]);
            write!(
                out,
                "s {id} {} {} {} {} {}",
                hex(&a),
                hex(&b),
                hex(&pattern),
                to.number,
                hex(&num)
            )
            .unwrap();
            write!(out, " {len} {weights} {flags} {nchars} {base} {w_one} {w_many} =").unwrap();

            let (coll, prefix, sp) = (
                cs.strnncoll(&a, &b, false),
                cs.strnncoll(&a, &b, true),
                cs.strnncollsp(&a, &b),
            );
            write!(out, " {} {} {}", coll.signum(), prefix.signum(), sp.signum()).unwrap();
            let mut dst = vec![0; len];
            let n = cs.strnxfrm(&mut dst, weights as u32, &a, flags);
            write!(
                out,
                " {} {}",
                hex(&dst[..n]),
                cs.strnxfrmlen(a.len() * cs.mbmaxlen as usize)
            )
            .unwrap();
            let (mut nr1, mut nr2) = (1, 4);
            cs.hash_sort(&a, &mut nr1, &mut nr2);
            write!(out, " {nr1:x}:{nr2:x}").unwrap();
            let (mut min, mut max) = (vec![0; len], vec![0; len]);
            match cs.like_range(&pattern, b'\\', b'_', b'%', &mut min, &mut max) {
                None => write!(out, " none").unwrap(),
                Some((x, y)) => write!(out, " {x}:{y}:{}{}", hex(&min), hex(&max)).unwrap(),
            }
            write!(out, " {}", cs.wildcmp(&a, &pattern, b'\\' as i32, w_one, w_many)).unwrap();
            match cs.strstr(&a, &b) {
                None => write!(out, " none").unwrap(),
                Some(m) => write!(out, " {}:{}", m.end, m.mb_len).unwrap(),
            }
            write!(
                out,
                " {} {} {}",
                cs.strcasecmp(&a, &b).signum(),
                cs.numchars(&a),
                cs.charpos(&a, nchars)
            )
            .unwrap();
            let (well_formed, error) = cs.well_formed_len(&a, nchars);
            write!(
                out,
                " {well_formed}:{} {} {}",
                error as u32,
                cs.lengthsp(&a),
                cs.propagate() as u32
            )
            .unwrap();
            for change in [CharsetInfo::caseup, CharsetInfo::casedn] {
                let mut s = a.clone();
                change(cs, &mut s);
                write!(out, " {}", hex(&s)).unwrap();
            }
            for change in [CharsetInfo::caseup_str, CharsetInfo::casedn_str] {
                let mut s = a.clone();
                // Where letters may become longer MySQL's debug build stops at names.
                if cs.caseup_multiply == 1 {
                    change(cs, &mut s);
                }
                write!(out, " {}", hex(&s)).unwrap();
            }
            let mut converted = vec![0; a.len() * to.mbmaxlen as usize];
            let (n, errors) = my_convert(&mut converted, to, &a, cs);
            write!(out, " {}{errors}", hex(&converted[..n])).unwrap();
            let (candidate, characters, _) = my_is_prefixidx_cand(cs, &pattern, b'\\' as i32, b'%' as i32);
            write!(out, " {}:{characters}", candidate as u32).unwrap();
            let (x, y) = (cs.strntol(&num, base), cs.strntoul(&num, base));
            write!(
                out,
                " {}:{}:{} {}:{}:{}",
                x.value, x.end, x.error, y.value, y.end, y.error
            )
            .unwrap();
            let (x, y) = (cs.strntoll(&num, base), cs.strntoull(&num, base));
            write!(
                out,
                " {}:{}:{} {}:{}:{}",
                x.value, x.end, x.error, y.value, y.end, y.error
            )
            .unwrap();
            let (x, y) = (cs.strntoull10rnd(&num, false), cs.strntoull10rnd(&num, true));
            write!(
                out,
                " {}:{}:{} {}:{}:{}",
                x.value, x.end, x.error, y.value, y.end, y.error
            )
            .unwrap();
            writeln!(
                out,
                " {} {}",
                cs.scan(&a, Sequence::Spaces),
                cs.scan(&num, Sequence::Inttail)
            )
            .unwrap();
        }
    }
}
