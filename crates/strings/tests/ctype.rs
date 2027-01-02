//! Weights as `HEX(WEIGHT_STRING(...))` of MySQL 9.7.4 gives them, and text of numbers. All collations and operations are compared
//! by `tools/compare_collations.py`.

use mysys::MyDecimal;
use strings::*;

fn cs(name: &str) -> &'static CharsetInfo {
    find_by_name(name.as_bytes()).expect("a collation")
}

fn weights(name: &str, s: &[u8], nweights: u32) -> String {
    let mut dst = [0; 200];
    let len = cs(name).strnxfrm(&mut dst, nweights, s, 0);
    dst[..len].iter().map(|b| format!("{b:02X}")).collect()
}

#[test]
fn weight_string() {
    for (name, text, nweights, want) in [
        (
            "utf8mb4_0900_ai_ci",
            "Aé ß中가",
            0,
            "1C471CAA02091E711E71FB40CE2D3BF53C73",
        ),
        (
            "utf8mb4_0900_as_cs",
            "aÄ",
            0,
            "1C471C47000000200020002B0000000200080002",
        ),
        (
            "utf8mb4_ja_0900_as_cs_ks",
            "あーアα漢",
            0,
            "1FB61FB61FB6FB861FB9563C0000002000200020002000200000000E000C0021000E000200020000000200020008",
        ),
        (
            "utf8mb4_zh_0900_as_cs",
            "a中㐀2",
            0,
            "BDC4B8207C2E1C3F0000002000200020002000000002000200020002",
        ),
        ("utf8mb4_hr_0900_ai_ci", "ljб", 0, "1D7754A51FC2"),
        (
            "utf8mb4_da_0900_as_cs",
            "Aaå",
            0,
            "1F9854A71F9854A70000002000200000020202230302",
        ),
        ("utf8mb4_general_ci", "aß😀", 5, "00410053FFFD00200020"),
        ("utf8mb4_unicode_ci", "ß a", 6, "0FEA0FEA02090E33020902090209"),
        ("utf8mb4_czech_ci", "chc", 3, "0EE20E60"),
        ("utf8mb4_bin", "aé", 4, "0000610000E9000020000020"),
        ("latin1_swedish_ci", "aZ", 3, "415A20"),
    ] {
        assert_eq!(weights(name, text.as_bytes(), nweights), want, "{name}");
    }
    assert_eq!(weights("latin1_german2_ci", b"\xE4\xDF", 4), "414553532020");
}

#[test]
fn comparison() {
    for (name, a, b, want) in [
        ("utf8mb4_0900_ai_ci", "résumé", "RESUME", 0),
        ("utf8mb4_0900_ai_ci", "a", "a ", -1),
        ("utf8mb4_general_ci", "a", "a  ", 0),
        ("utf8mb4_general_ci", "a\t", "a", -1),
        ("utf8mb4_bin", "a", "A", 1),
        ("utf8mb4_hu_0900_ai_ci", "cukor", "csak", -1),
        ("binary", "a", "a ", -1),
    ] {
        assert_eq!(
            cs(name).strnncollsp(a.as_bytes(), b.as_bytes()).signum(),
            want,
            "{name} {a} {b}"
        );
    }
}

#[test]
fn text_of_numbers() {
    let mut s = SqlString::default();
    let mut real = |num, decimals| {
        s.set_real(num, decimals, my_charset_utf8mb4_0900_ai_ci);
        String::from_utf8(s.as_bytes().to_vec()).unwrap()
    };
    for (num, want) in [
        (1e15, "1e15"),
        (1e14, "100000000000000"),
        (0.1 + 0.2, "0.30000000000000004"),
        (-1.5e-20, "-1.5e-20"),
        (f64::MAX, "1.7976931348623157e308"),
    ] {
        assert_eq!(real(num, 31), want);
    }
    assert_eq!(real(2.5, 3), "2.500");

    s.set_int(-1, true, my_charset_latin1);
    assert_eq!(s.as_bytes(), b"18446744073709551615");
    let d = MyDecimal::from_ascii(b"-12.345");
    str_set_decimal(&mut (), 0, &d, &mut s, my_charset_latin1, 2);
    assert_eq!(s.as_bytes(), b"-12.35");
    my_decimal2string(&mut (), 0, &MyDecimal::from_ascii(b"1.5"), 6, 2, &mut s);
    assert_eq!(s.as_bytes(), b"0001.50");
    let mut back = MyDecimal::ZERO;
    let result = str2my_decimal(&mut (), 0, b"1.5 x", my_charset_latin1, &mut back);
    assert_eq!(
        (result, back),
        (mysys::decimal::E_DEC_TRUNCATED, MyDecimal::from_ascii(b"1.5"))
    );
}

#[test]
fn conversion() {
    let mut s = SqlString::default();
    assert_eq!(
        s.copy_converted("aéα".as_bytes(), my_charset_utf8mb4_bin, my_charset_latin1),
        1
    );
    assert_eq!(s.as_bytes(), b"a\xE9?");
    assert_eq!(s.append_converted(b"\xFF", my_charset_bin), 0);
    assert_eq!(s.as_bytes(), b"a\xE9?\xFF");
    assert!(!s.needs_conversion(None) && s.needs_conversion(Some(my_charset_utf8mb4_bin)));
    // In place the longer letter runs over what follows it.
    let mut name = "\u{23F}abc".as_bytes().to_vec();
    my_charset_utf8mb4_0900_ai_ci.caseup(&mut name);
    assert_eq!(name, "\u{2C7E}".as_bytes());
}

/// A hash join and DISTINCT find out by the key what is equal: it has to agree with the comparison in every collation.
#[test]
fn keys_are_the_same_for_equal_texts() {
    let parts = [
        "a", "A", "á", "s", "ß", "ss", "ch", "c", "h", "é", "中", "文", " ", "\t", "\u{a0}", "\0", "Š", "ﷺ", "😀",
        "ae", "ä",
    ];
    for cs in all_charsets() {
        let texts: Vec<Vec<u8>> = parts
            .iter()
            .flat_map(|x| ["", "a", "é", " ", "s"].map(|y| format!("{x}{y}")))
            // The weights of Thai text end at a zero byte, as MySQL's do; its comparison goes on.
            .filter(|text| cs.m_coll_name != "tis620_thai_ci" || !text.contains('\0'))
            .filter_map(|text| {
                let chars = text.chars().map(|c| {
                    let mut to = [0; 8];
                    let n = cs.wc_mb(c as u32, &mut to);
                    (n > 0).then(|| to[..n as usize].to_vec())
                });
                chars.collect::<Option<Vec<_>>>().map(|c| c.concat())
            })
            .collect();
        let key = |text: &Vec<u8>| {
            let mut key = Vec::new();
            cs.append_distinct_key(text, &mut key);
            key
        };
        let keys: Vec<_> = texts.iter().map(key).collect();
        for (a, x) in texts.iter().zip(&keys) {
            for (b, y) in texts.iter().zip(&keys) {
                let is_equal = cs.strnncollsp(a, b) == 0;
                assert_eq!(x == y, is_equal, "{}: {a:x?} {b:x?}", cs.m_coll_name);
            }
        }
    }
}
