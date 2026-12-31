// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item_strfunc.cc (mysql_generate_uuid), libs/mysql/gtid/uuid.cpp, mysys/my_gethwaddr.cc.

//! `UUID()`, and the server's own in `auto.cnf`: version 1, of the time and the address of a network card.

use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

pub const UUID_LENGTH: usize = 36;

/// Between 1582-10-15 and 1970-01-01, in units of 100 nanoseconds.
const UUID_TIME_OFFSET: u64 = 141_427 * 24 * 60 * 60 * 1000 * 1000 * 10;
const UUID_VERSION: u16 = 0x1000;
const UUID_VARIANT: u16 = 0x8000;

struct Generator {
    /// The time in the last one; 0 before the first.
    uuid_time: u64,
    /// How far the times given are ahead of the clock.
    nanoseq: u64,
    clock_seq: u16,
    node: [u8; 6],
}

static GENERATOR: Mutex<Generator> = Mutex::new(Generator {
    uuid_time: 0,
    nanoseq: 0,
    clock_seq: 0,
    node: [0; 6],
});

/// `my_gethwaddr`: any that is not zero.
fn my_gethwaddr() -> Option<[u8; 6]> {
    let cards = std::fs::read_dir("/sys/class/net").ok()?;
    let address = |card: std::fs::DirEntry| {
        let text = std::fs::read_to_string(card.path().join("address")).ok()?;
        let parts: Option<Vec<u8>> = text.trim().split(':').map(|p| u8::from_str_radix(p, 16).ok()).collect();
        <[u8; 6]>::try_from(parts?).ok().filter(|a| *a != [0; 6])
    };
    cards.flatten().find_map(address)
}

fn random() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    std::hash::RandomState::new().build_hasher().finish()
}

/// `my_getsystime`, in units of 100 nanoseconds.
fn my_getsystime() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.map_or(0, |d| (d.as_nanos() / 100) as u64)
}

/// `mysql_generate_uuid`: never the same twice, also when the clock is set back.
pub fn mysql_generate_uuid() -> String {
    let mut g = GENERATOR.lock().unwrap_or_else(|e| e.into_inner());
    let new_clock_seq = || (random() % 16383) as u16 | UUID_VARIANT;
    if g.uuid_time == 0 {
        g.node = my_gethwaddr().unwrap_or_else(|| random().to_le_bytes()[..6].try_into().expect("six of eight"));
        g.clock_seq = new_clock_seq();
    }
    let mut tv = my_getsystime() + UUID_TIME_OFFSET + g.nanoseq;
    if tv > g.uuid_time {
        let delta = g.nanoseq.min(tv - g.uuid_time - 1);
        tv -= delta;
        g.nanoseq -= delta;
    } else {
        if tv == g.uuid_time {
            g.nanoseq += 1;
            tv += 1;
        }
        if tv <= g.uuid_time {
            g.clock_seq = new_clock_seq();
            tv = my_getsystime() + UUID_TIME_OFFSET;
            g.nanoseq = 0;
        }
    }
    g.uuid_time = tv;
    let node: String = g.node.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{:08x}-{:04x}-{:04x}-{:04x}-{node}",
        tv as u32,
        (tv >> 32) as u16,
        (tv >> 48) as u16 | UUID_VERSION,
        g.clock_seq
    )
}

/// `Uuid::is_valid`: 32 hexadecimal digits, with all four dashes or none, and with or without braces around the former.
pub fn is_valid(text: &[u8]) -> bool {
    let (text, dashes) = match text {
        [b'{', inner @ .., b'}'] if inner.len() == UUID_LENGTH => (inner, true),
        _ => (text, text.len() == UUID_LENGTH),
    };
    let digit = |(i, c): (usize, &u8)| match i {
        8 | 13 | 18 | 23 if dashes => *c == b'-',
        _ => c.is_ascii_hexdigit(),
    };
    (dashes || text.len() == 32) && text.iter().enumerate().all(digit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuids_grow_and_are_valid() {
        let all: Vec<String> = (0..1000).map(|_| mysql_generate_uuid()).collect();
        let time = |u: &String| u64::from_str_radix(&[&u[15..18], &u[9..13], &u[..8]].concat(), 16).unwrap();
        assert!(all.iter().all(|u| is_valid(u.as_bytes()) && &u[14..15] == "1"));
        assert!(all.windows(2).all(|w| time(&w[0]) < time(&w[1])));
        // What IS_UUID() of MySQL says.
        for (text, valid) in [
            ("6ccd780c-baba-1026-9564-5b8c656024db", true),
            ("6CCD780C-BABA-1026-9564-5B8C656024DB", true),
            ("6ccd780cbaba102695645b8c656024db", true),
            ("{6ccd780c-baba-1026-9564-5b8c656024db}", true),
            ("{6ccd780cbaba102695645b8c656024db}", false),
            ("6ccd780c-baba-1026-9564-5b8c6560", false),
            ("6ccd780c-baba-1026-95645b8c-656024db", false),
        ] {
            assert_eq!(is_valid(text.as_bytes()), valid, "{text}");
        }
    }
}
