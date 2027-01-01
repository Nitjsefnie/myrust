//! `ha_rows DIR DATABASE [SEED]`: the rows of every InnoDB table in DIR/DATABASE through the engine's handler, by the table and
//! by each of its keys. Before a table stands `#table` and its columns; the values are hexadecimal digits.
//!
//! With SEED rows are deleted, changed and inserted before: rows get values of other rows.

mod common;

use common::*;
use ha_innodb::*;
use handler::*;
use innodb::fil0fil::*;
use session::Thd;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;

fn random(seed: &mut u64) -> usize {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    (*seed >> 33) as usize
}

fn scan(thd: &mut Thd, t: &mut Table, key: Option<u32>) -> Vec<String> {
    let mut rows = Vec::new();
    match key {
        None => t.ha_rnd_init(thd, true).unwrap(),
        Some(k) => t.ha_index_init(thd, k, true).unwrap(),
    }
    let mut first = true;
    loop {
        let r = match key {
            None => t.ha_rnd_next(thd),
            Some(_) if std::mem::take(&mut first) => t.ha_index_first(thd),
            Some(_) => t.ha_index_next(thd),
        };
        match r {
            Ok(()) => rows.push(row_text(thd, t)),
            Err(errors::HaError::END_OF_FILE) => break,
            Err(e) => panic!("{}: {e:?}", t.share.table_name),
        }
    }
    t.ha_index_or_rnd_end().unwrap();
    rows
}

/// Deletes, changes and inserts rows; what is refused as a duplicate stays as it was.
fn change(thd: &mut Thd, share: &Arc<TableShare>, seed: &mut u64) -> [usize; 4] {
    let mut n = [0; 4];
    let mut t = open(thd, share, ExternalLock::Write);
    t.ha_rnd_init(thd, true).unwrap();
    let mut kept: Vec<Record> = Vec::new();
    while t.ha_rnd_next(thd).is_ok() {
        if random(seed) % 3 == 0 {
            kept.push(t.record[0].clone());
        }
        match random(seed) % 5 {
            0 => {
                t.ha_delete_row(thd, 0).unwrap();
                n[0] += 1;
            }
            1 | 2 if !kept.is_empty() => {
                // The row gets about half of the values of another one.
                let (old, other) = (t.record[0].clone(), &kept[random(seed) % kept.len()]);
                t.record[1].copy_from(&old);
                for f in share.fields.iter().filter(|f| f.stored_in_db()) {
                    if random(seed) % 2 == 0 {
                        let at = f.offset as usize..(f.offset + f.pack_length()) as usize;
                        t.record[0].buf[at.clone()].copy_from_slice(&other.buf[at]);
                        if f.null_bit != 0 {
                            let (o, bit) = (f.null_offset as usize, f.null_bit);
                            t.record[0].buf[o] = t.record[0].buf[o] & !bit | other.buf[o] & bit;
                        }
                        if let Some(b) = other.blobs.get(f.blob_index as usize).filter(|_| f.is_blob()) {
                            t.record[0].blobs[f.blob_index as usize].clone_from(b);
                        }
                    }
                }
                match t.ha_update_row(thd) {
                    Ok(()) | Err(errors::HaError::RECORD_IS_THE_SAME) => n[1] += 1,
                    Err(errors::HaError::FOUND_DUPP_KEY) => n[3] += 1,
                    Err(e) => panic!("update of {}: {e:?}", share.table_name),
                }
            }
            _ => (),
        }
    }
    t.ha_rnd_end().unwrap();
    for r in &kept {
        t.record[0].copy_from(r);
        match t.ha_write_row(thd) {
            Ok(()) => n[2] += 1,
            Err(errors::HaError::FOUND_DUPP_KEY) => n[3] += 1,
            Err(e) => panic!("insert into {}: {e:?}", share.table_name),
        }
    }
    close(thd, t);
    n
}

fn main() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let system = Datafile::open_read_only(&Path::new(&args[0]).join("ibdata1")).unwrap();
    innodb::univ::srv_page_size_set(system.page_size.logical);
    charsets_init();
    let cfg = config(Path::new(&args[0]));
    let hton = InnobaseHton::start(&cfg).unwrap();
    hton.dict_recover(&cfg, |_| None, &[]).unwrap();
    let mut seed = args.get(2).map(|s| s.parse::<u64>().unwrap());
    let thd = &mut Thd::new(1);
    let mut out = std::io::stdout().lock();
    for id in fil_system().scanned_ids() {
        let path = fil_system().get_scanned_filename_by_space_id(id).unwrap();
        if !path.starts_with(&format!("./{}/", args[1])) {
            continue;
        }
        if let Err(e) = fil_ibd_open(id, &fil_path_to_space_name(&path), &path) {
            eprintln!("{path}: {e}");
            continue;
        }
        for dd in tables_of(id) {
            let dd = Arc::new(dd);
            let Some(share) = share_of(thd, &dd, &hton) else {
                continue;
            };
            if let Some(seed) = &mut seed
                && dd.columns.iter().all(|c| !c.is_virtual)
            {
                let n = change(thd, &share, seed);
                eprintln!("{}: deleted, changed, inserted, refused: {n:?}", share.table_name);
            }
            let mut t = match Table::open(thd, share.clone(), 0) {
                Ok(_) => open(thd, &share, ExternalLock::Read),
                Err(_) => {
                    eprintln!("{path}: not opened");
                    continue;
                }
            };
            let mut rows = scan(thd, &mut t, None);
            rows.sort();
            let columns = share.fields.iter().filter(|f| f.stored_in_db());
            let names: Vec<_> = columns.map(|f| f.field_name.clone()).collect();
            writeln!(out, "#table\t{}\t{}", share.table_name, names.join("\t")).unwrap();
            rows.iter().for_each(|r| writeln!(out, "{r}").unwrap());
            for k in 0..share.keys.len() as u32 {
                let mut by_key = scan(thd, &mut t, Some(k));
                by_key.sort();
                assert!(by_key == rows, "{}: key {k} has other rows", share.table_name);
            }
            close(thd, t);
        }
    }
    hton.shutdown().unwrap();
}
