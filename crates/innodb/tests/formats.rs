//! Reads a tablespace that MySQL 9.7.4 wrote: all row formats, all kinds of columns, instant columns in several row
//! versions, long values. What is expected is MySQL's own `SELECT` of the same tables (`data/make.sh`).

mod common;

use common::*;
use innodb::buf0checksum::*;
use innodb::dict0sdi::*;
use innodb::fil0fil::*;
use innodb::fsp0fsp::*;
use innodb::row0sel::*;

fn inflate(b: &[u8]) -> Vec<u8> {
    miniz_oxide::inflate::decompress_to_vec_zlib(b).unwrap()
}

#[test]
fn rows_of_mysql() {
    let path = std::env::temp_dir().join(format!("innodb-formats-{}.ibd", std::process::id()));
    std::fs::write(&path, inflate(include_bytes!("data/formats.ibd.z"))).unwrap();
    let file = Datafile::open_read_only(&path);
    std::fs::remove_file(&path).unwrap();
    let file = file.unwrap();
    let mut page = vec![0; file.page_size.physical];
    for n in 0..file.size {
        file.read_raw(n, &mut page).unwrap();
        assert!(
            !buf_page_is_corrupted(&page, srv_checksum_algorithm_t::CRC32),
            "page {n}"
        );
    }

    let expected = String::from_utf8(inflate(include_bytes!("data/formats.tsv.z"))).unwrap();
    let sdi = dict_sdi_read_all(&file, file.space_id).unwrap().unwrap();
    let mut seen = 0;
    for (_, _, json) in sdi.iter().filter(|s| s.0 == SDI_TYPE_TABLE) {
        let info = table_from_sdi(json, file.space_id).unwrap();
        let t = &info.table;
        let name = t.name.strip_prefix("fx/").unwrap();
        let want: Vec<_> = expected
            .lines()
            .filter(|l| l.split('\t').next() == Some(name))
            .collect();
        let mut n_rows = Vec::new();
        for index in &t.indexes {
            assert!(!fseg_page_is_free(&file, file.space_id, index.page).unwrap());
            let mut rows = Vec::new();
            let (mut entry, mut value) = Default::default();
            row_scan_index(&file, index, |p, rec, offsets| {
                rebuild(p, rec, index, offsets, &mut entry);
                let mut row = name.to_string();
                for n in 0..t.n_user_cols() {
                    // The primary key's columns come first, then the others in the table's order.
                    let Some(pos) = index.get_col_pos(n, false, false) else {
                        continue;
                    };
                    Vec::clear(&mut value);
                    let some = row_sel_fetch_field(&file, index, p, rec, offsets, pos, &mut value)?;
                    row += "\t";
                    row += &match some {
                        false => "NULL".to_string(),
                        true if name == "lob_versions" && n == 1 => value.len().to_string(),
                        true => text(&info.show[n], &value)
                            .replace('\\', "\\\\")
                            .replace('\t', "\\t")
                            .replace('\n', "\\n"),
                    };
                }
                rows.push(row);
                Ok(true)
            })
            .unwrap();
            n_rows.push(rows.len());
            if index.is_clustered() {
                assert_eq!(rows.len(), want.len(), "{name}");
                for (r, w) in rows.iter().zip(&want) {
                    let at = r
                        .bytes()
                        .zip(w.bytes())
                        .position(|(a, b)| a != b)
                        .unwrap_or(r.len().min(w.len()));
                    assert!(
                        r == w,
                        "{name}: {:.40} … at {at}: {:.60?} {:.60?}",
                        r,
                        r.get(at..),
                        w.get(at..)
                    );
                }
                seen += rows.len();
            }
        }
        assert!(n_rows.iter().all(|n| *n == n_rows[0]), "{name}: {n_rows:?}");
    }
    assert_eq!(seen, expected.lines().count());
}
