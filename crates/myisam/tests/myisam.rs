//! Random operations on tables of the engine MyISAM, against `myisam.tsv`: what MySQL 9.7.4 answered to `tools/myisam_cases.py`, and what its
//! files were afterwards.

#[path = "../../handler/tests/common/mod.rs"]
mod common;

#[path = "../../handler/tests/common/rows.rs"]
mod rows;

use handler::{ExternalLock, HaAdmin, T_EXTEND, Table};
use myisam::MyisamHton;
use rows::Case;
use session::Thd;

/// The same as in `tools/myisam_cases.py`: what belongs to the process, the opening and the moment is left out of the head of a .MYI,
/// and what is behind the keys of a page.
fn checksum_of_index(mut file: Vec<u8>) -> u32 {
    let (keys, blocks) = (usize::from(file[18]), usize::from(file[21]));
    file[108..116].fill(0);
    file[120..124].fill(0);
    let version = 124 + 8 * (keys + blocks) + 8;
    file[version..version + 4].fill(0);
    file[version + 12..version + 36].fill(0);
    let number = |bytes: &[u8]| bytes.iter().fold(0, |n, &b| n << 8 | usize::from(b));
    let base = version + 44 + 4 * number(&file[14..16]);
    let keystart = number(&file[base..base + 8]);
    for page in file[keystart..].chunks_mut(1024) {
        let used = number(&page[..2]) & 32767;
        // A free page begins with the place of the next one.
        let kept = if (2..=1024).contains(&used) { used } else { 8 };
        page[kept..].fill(0);
    }
    crc32(&file)
}

fn crc32(bytes: &[u8]) -> u32 {
    !bytes.iter().fold(!0, |crc, &b| {
        (0..8).fold(crc ^ u32::from(b), |c, _| {
            if c & 1 != 0 { 0xedb8_8320 ^ (c >> 1) } else { c >> 1 }
        })
    })
}

/// `M`: the checksums of the files after the table has been closed; `N`: again after CHECK TABLE … EXTENDED and OPTIMIZE TABLE.
fn files(thd: &mut Thd, case: &mut Case, words: &[&str]) -> Option<(String, String)> {
    let [letter @ ("M" | "N"), expected] = words else {
        return None;
    };
    if *letter == "N" {
        case.table = Table::open(thd, case.table.share.clone(), 0).unwrap();
        case.table.ha_external_lock(thd, ExternalLock::Write).unwrap();
        assert_eq!(case.table.ha_check(thd, T_EXTEND), HaAdmin::Ok);
        let optimized = optimize(thd, &mut case.table);
        assert!(matches!(optimized, HaAdmin::Ok | HaAdmin::AlreadyDone));
    }
    case.table.ha_external_lock(thd, ExternalLock::Unlock).unwrap();
    case.table.file.close().unwrap();
    let path = &case.table.share.normalized_path;
    let read = |extension| std::fs::read(format!("{path}{extension}")).unwrap();
    let ours = format!("{} {}", crc32(&read(".MYD")), checksum_of_index(read(".MYI")));
    Some((expected.to_string(), ours))
}

#[test]
fn rows_and_files_are_those_of_mysql() {
    let directory = format!("{}/myisam", env!("CARGO_TARGET_TMPDIR"));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    let engine = std::sync::Arc::new(MyisamHton);
    rows::rows_come_as_from_mysql(include_str!("myisam.tsv"), engine, &directory, files);
}

fn optimize(thd: &mut Thd, table: &mut Table) -> HaAdmin {
    let (file, mut cx, _) = table.parts(thd);
    file.optimize(&mut cx, 0)
}
