// Copyright (c) 2026, Oracle and/or its affiliates.

//! Sets of GTIDs. The expected texts are MySQL's: `gtid_subtract.txt` has what `GTID_SUBTRACT(text, '')` gives.

use binlog_event::gtid::*;
use binlog_event::gtid_strconv::decode_gtid_set;

#[test]
fn texts_of_gtid_subtract() {
    for line in include_str!("gtid_subtract.txt").lines() {
        let (text, expected) = line.split_once('|').unwrap();
        let found = match decode_gtid_set(text.as_bytes()) {
            Ok(set) => set.to_string().replace('\n', "/"),
            Err(message) => format!("E {}", String::from_utf8(message).unwrap()),
        };
        assert_eq!(found, expected, "{text}");
    }
}

fn set(text: &str) -> GtidSet {
    let id = "11111111-1111-1111-1111-11111111111";
    let text = text.replace("a:", &format!("{id}1:")).replace("b:", &format!("{id}2:"));
    GtidSet::parse(text.as_bytes()).unwrap().set
}

#[test]
fn set_operations_and_encoding() {
    let a = set("a:1-5:10-20:30");
    let mut minus = a.clone();
    minus.remove_gtid_set(&set("a:3-12:30, b:1"));
    assert_eq!(minus, set("a:1-2:13-20"));
    let mut plus = minus.clone();
    plus.add_gtid_set(&set("a:3-12:21:30,b:7"));
    assert_eq!(plus, set("a:1-21:30,b:7"));
    assert_eq!(a.intersection(&set("a:5-10:40")), set("a:5:10"));
    for (sub, of, expected) in [
        ("a:1-3", "a:1-5:7", true),
        ("a:1-3:7", "a:1-5:7", true),
        ("a:4-6", "a:1-5:7", false),
        ("b:1", "a:1", false),
        ("", "", true),
    ] {
        assert_eq!(set(sub).is_subset(&set(of)), expected, "{sub} in {of}");
    }
    assert!(a.is_intersection_nonempty(&set("a:6-10")) && !a.is_intersection_nonempty(&set("a:6-9:21-29,b:1")));
    for text in ["", "a:1-5:10,b:1", "a:1-5:tag:1:x1:7,b:1:tag:9"] {
        let set = set(text);
        let mut bytes = Vec::new();
        set.encode(&mut bytes, false);
        let mut rest = bytes.as_slice();
        assert_eq!(GtidSet::decode(&mut rest), Ok(set));
        assert!(rest.is_empty());
    }
}

#[test]
fn specifications() {
    let id = "11111111-1111-1111-1111-111111111111";
    let text =
        |t: &str| GtidSpecification::parse(t.replace('@', id).as_bytes()).map(|s| s.to_string().replace(id, "@"));
    // unittest/gunit/gtid_specification_parsing-t.cc
    for (from, to) in [
        ("auTomatic", "AUTOMATIC"),
        ("anonymous", "ANONYMOUS"),
        ("@:4", "@:4"),
        (" @ : 4 ", "@:4"),
        ("AUTOMATIC: taG1", "AUTOMATIC:tag1"),
        ("AUTOMATIC:_tag_", "AUTOMATIC:_tag_"),
        ("@: TAG : 4", "@:tag:4"),
    ] {
        assert_eq!(text(from).as_deref(), Ok(to), "{from}");
    }
    for bad in [
        "",
        "AUTOMATIC:",
        "AUTOMATIC:1a",
        "AUTOMATIC tag",
        "AUTOMATIC:a b",
        "@",
        "@:",
        "@:0",
        "@:-1",
        "@:tag",
        "@:1:2",
        "@:1-2",
        "@:tag:0",
    ] {
        assert!(text(bad).is_err(), "{bad}");
    }
}
