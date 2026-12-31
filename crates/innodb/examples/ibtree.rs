//! `ibtree DIR DATABASE SEED STEPS THREADS POOL_MIB`: changes the tables of DIR/DATABASE at random through their B-trees and
//! closes the directory. They are `(k VARBINARY(200), a INT NOT NULL, b LONGBLOB, PRIMARY KEY (k), KEY (a))` and empty.
//! Prints for each what `SELECT COUNT(*), SUM(CRC32(k)), SUM(a), SUM(LENGTH(b)), SUM(CRC32(b))` has to give.

#[path = "../tests/common/mod.rs"]
mod common;

use std::path::Path;

use common::table_from_sdi;
use common::tree::*;
use innodb::buf0buf::*;
use innodb::dict0sdi::*;
use innodb::fil0fil::*;
use innodb::srv0start::*;
use innodb::univ::*;

fn crc32(data: &[u8]) -> u64 {
    let step = |c: u32, _| if c & 1 == 1 { c >> 1 ^ 0xEDB8_8320 } else { c >> 1 };
    let byte = |c: u32, b: &u8| (0..8).fold(c ^ *b as u32, step);
    !data.iter().fold(u32::MAX, byte) as u64
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let num = |i: usize| args[i].parse::<usize>();
    let system = Datafile::open_read_only(&Path::new(&args[0]).join("ibdata1"))?;
    srv_page_size_set(system.page_size.logical);
    let mut cfg = srv_config_t::new(&args[0]);
    cfg.buffer_pool_size = num(5)? << 20;
    let srv = srv_start(&cfg)?;
    for id in fil_system().scanned_ids() {
        let path = fil_system().get_scanned_filename_by_space_id(id).unwrap();
        if !path.starts_with(&format!("./{}/", args[1])) {
            continue;
        }
        fil_ibd_open(id, &fil_path_to_space_name(&path), &path)?;
        let sdi = dict_sdi_read_all(&buf_pool(), id)?.unwrap_or_default();
        let json = sdi.iter().find(|s| s.0 == SDI_TYPE_TABLE).ok_or("no table")?;
        let t = table_from_sdi(&json.2, id).ok_or("no table")?.table;
        let (steps, seed) = (num(3)?, num(2)? as u64 * 10000 + id as u64 * 100);
        let mut models = vec![Model::new(); num(4)?];
        std::thread::scope(|s| {
            for (n, m) in models.iter_mut().enumerate() {
                let t = &t;
                s.spawn(move || plan(n as u8, seed + n as u64 + 1, steps, m, |op| apply(t, &op)));
            }
        });
        let model: Model = models.into_iter().flatten().collect();
        check(&t, &model);
        let mut sums = [0; 5];
        for (k, &(a, len)) in &model {
            for (s, v) in sums
                .iter_mut()
                .zip([1, crc32(k), a as u64, len as u64, crc32(&blob(a, len))])
            {
                *s += v;
            }
        }
        println!("{path}\t{}", sums.map(|s| s.to_string()).join("\t"));
    }
    srv.shutdown()?;
    Ok(())
}
