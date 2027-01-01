// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, mysys/checksum.cc.

use std::sync::LazyLock;

/// `my_checksum`: zlib's CRC-32, going on from that of what stood before (0 for nothing).
pub fn my_checksum(crc: u32, data: &[u8]) -> u32 {
    static TABLE: LazyLock<[u32; 256]> = LazyLock::new(|| {
        std::array::from_fn(|i| (0..8).fold(i as u32, |c, _| if c & 1 != 0 { c >> 1 ^ 0xEDB8_8320 } else { c >> 1 }))
    });
    let table = &*TABLE;
    !data.iter().fold(!crc, |c, &b| table[(c as u8 ^ b) as usize] ^ c >> 8)
}

#[test]
fn goes_on_from_the_part_before() {
    // SELECT CRC32('123456789') on MySQL 9.7.4
    assert_eq!(my_checksum(0, b"123456789"), 3_421_780_262);
    assert_eq!(my_checksum(my_checksum(0, b"1234"), b"56789"), 3_421_780_262);
}
