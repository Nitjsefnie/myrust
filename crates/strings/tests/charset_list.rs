//! The registry against `information_schema.collations` of MySQL 9.7.4 (`collations.tsv`: name, character set, id,
//! default, sortlen, pad attribute).

use strings::*;

#[test]
fn registry_is_that_of_mysql() {
    let list = include_str!("collations.tsv");
    assert_eq!(list.lines().count(), all_charsets().len());
    for (line, cs) in list.lines().zip(all_charsets()) {
        let default = if cs.is_primary() { "Yes" } else { "" };
        let pad = if cs.pad_attribute == Pad::NoPad {
            "NO PAD"
        } else {
            "PAD SPACE"
        };
        let ours = format!(
            "{}\t{}\t{}\t{default}\t{}\t{pad}",
            cs.m_coll_name, cs.csname, cs.number, cs.strxfrm_multiply
        );
        assert_eq!(line, ours);
        assert!(std::ptr::eq(cs, find_by_id(cs.number).unwrap()));
        assert!(std::ptr::eq(
            cs,
            find_by_name(cs.m_coll_name.to_uppercase().as_bytes()).unwrap()
        ));
        assert_eq!(find_primary(cs.csname.as_bytes()).unwrap().number, cs.primary_number);
    }
    assert_eq!(my_charset_utf8mb4_0900_ai_ci.number, 255);
    assert_eq!(find_primary(b"UTF8MB4").unwrap(), my_charset_utf8mb4_0900_ai_ci);
    assert_eq!(find_default_binary(b"utf8mb4").unwrap(), my_charset_utf8mb4_bin);
    assert_eq!(my_charset_latin1.to_upper.unwrap()[0xe9], 0xc9);
    assert!(find_by_name(b"filename").is_none() && find_by_id(0).is_none());
}

#[test]
fn string_is_a_buffer() {
    let mut s = SqlString::from_static(b"abc", my_charset_latin1);
    s.push(b'd');
    assert_eq!(s.as_bytes(), b"abcd");
    let capacity = s.as_mut_vec().capacity();
    s.set_static(b"xyz", my_charset_bin);
    s.truncate(2);
    assert_eq!((s.as_bytes(), s.charset()), (&b"xy"[..], my_charset_bin));
    assert_eq!(s.clear().capacity(), capacity);
}
