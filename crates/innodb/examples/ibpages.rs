//! `ibpages DIR SEED STEPS THREADS CAPACITY_MIB OUT DATABASE POOL_MIB`: changes index pages of the tables in DIR/DATABASE at
//! random, writes to OUT what every changed page must look like after a recovery (tablespace, page number, page), and
//! ends without closing anything. OUT is compared with what MySQL's recovery and ours make of the directory.

#[path = "../tests/common/mod.rs"]
mod common;

use std::io::Write;
use std::path::Path;

use common::pages::*;
use innodb::buf0buf::*;
use innodb::fil0fil::*;
use innodb::log0log::*;
use innodb::page0page::*;
use innodb::srv0start::*;
use innodb::sync0rw::*;
use innodb::univ::*;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let num = |i: usize| args[i].parse::<usize>();
    let system = Datafile::open_read_only(&Path::new(&args[0]).join("ibdata1"))?;
    srv_page_size_set(system.page_size.logical);
    let mut cfg = srv_config_t::new(&args[0]);
    cfg.buffer_pool_size = num(7)? << 20;
    cfg.redo_log_capacity = (num(4)? as u64) << 20;
    let mut srv = srv_start(&cfg)?;
    let mut all = Vec::new();
    for id in fil_system().scanned_ids() {
        let path = fil_system().get_scanned_filename_by_space_id(id).unwrap();
        if path.starts_with(&format!("./{}/", args[6])) {
            fil_ibd_open(id, &fil_path_to_space_name(&path), &path)?;
            all.extend(targets(id)?);
        }
    }
    let start = log_sys().get_lsn();
    let (steps, seed) = (num(2)?, num(1)? as u64);
    std::thread::scope(|s| {
        for n in 0..num(3).unwrap() {
            let all = &all;
            std::thread::Builder::new()
                .spawn_scoped(s, move || work(all, seed * 1000 + n as u64 + 1, steps).unwrap())
                .unwrap();
        }
    });
    // The pages that the threads have not written yet are what a recovery has to make.
    srv.stop_threads();
    log_sys().flush_to_disk();
    let n_dirty = buf_pool().n_dirty();
    let mut out = std::io::BufWriter::new(std::fs::File::create(&args[5])?);
    let mut n = 0;
    for id in fil_space_ids() {
        for page_no in 0..fil_space_get(id).unwrap().size() {
            let g = buf_pool().page_get(page_id_t::new(id, page_no), RW_S_LATCH)?;
            if g.newest_modification() > start {
                if let Err(e) = page_simple_validate(g.data())
                    && innodb::fil0types::fil_page_index_page_check(g.data())
                {
                    return Err(format!("{}: {e}", g.id()).into());
                }
                out.write_all(&id.to_be_bytes())?;
                out.write_all(&page_no.to_be_bytes())?;
                out.write_all(g.data())?;
                n += 1;
            }
        }
    }
    out.flush()?;
    println!(
        "{} indexes, log {} to {}, checkpoint {}, {n} pages changed, {} dirty when it stopped",
        all.len(),
        start,
        log_sys().get_lsn(),
        log_sys().last_checkpoint_lsn(),
        n_dirty
    );
    // Nothing is closed or written: what a kill leaves, without a core dump.
    std::process::exit(134)
}
