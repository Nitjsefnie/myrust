//! Applies the redo log of a data directory to its files, as a server does that starts after a crash, and closes the
//! directory cleanly: `ibrecover DIR [BUFFER POOL MiB]`. Nothing is rolled back.

use std::path::Path;

use innodb::fil0fil::*;
use innodb::srv0start::*;
use innodb::univ::*;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let dir = args.next().ok_or("no directory")?;
    let mib: usize = args.next().map_or(Ok(128), |n| n.parse())?;
    let system = Datafile::open_read_only(&Path::new(&dir).join("ibdata1"))?;
    srv_page_size_set(system.page_size.logical);
    let mut cfg = srv_config_t::new(&dir);
    cfg.buffer_pool_size = mib << 20;
    let srv = srv_start(&cfg)?;
    let r = &srv.recovery;
    println!(
        "checkpoint {}, log up to {}, {} records on {} pages, {} pages mended, {} tables' metadata",
        r.checkpoint_lsn,
        r.recovered_lsn,
        r.n_records,
        r.n_pages,
        r.n_mended,
        r.metadata.len()
    );
    srv.shutdown()?;
    Ok(())
}
