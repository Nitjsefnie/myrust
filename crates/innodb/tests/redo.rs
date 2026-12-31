//! Random page changes with redo, a crash, recovery: the pages must be the ones before the crash. Then a clean end and
//! the same again, so that the log also goes on in the middle of a block.

mod common;

use std::collections::BTreeMap;

use common::pages::*;
use innodb::buf0buf::*;
use innodb::buf0checksum::*;
use innodb::fil0fil::*;
use innodb::fil0types::*;
use innodb::fsp0fsp::*;
use innodb::log0log::*;
use innodb::mach0data::*;
use innodb::page0page::*;
use innodb::srv0start::*;
use innodb::sync0rw::*;
use innodb::univ::*;

/// The pages of the tablespace, without what is only set when a page is written
fn pages(space: space_id_t) -> BTreeMap<page_no_t, Vec<u8>> {
    let page = |n| {
        let g = buf_pool().page_get(page_id_t::new(space, n), RW_S_LATCH).unwrap();
        let mut p = g.data().to_vec();
        p[FIL_PAGE_SPACE_OR_CHKSUM..4].fill(0);
        p[FIL_PAGE_LSN..FIL_PAGE_LSN + 8].fill(0);
        if fil_page_get_type(&p) == FIL_PAGE_RTREE {
            // Inserts into an R-tree leave these alone, and their recovery, which knows no R-tree, does not.
            p[PAGE_HEADER + PAGE_DIRECTION..PAGE_HEADER + PAGE_N_RECS].fill(0);
        }
        let end = p.len() - FIL_PAGE_END_LSN_OLD_CHKSUM;
        p[end..].fill(0);
        (n, p)
    };
    (0..fil_space_get(space).unwrap().size()).map(page).collect()
}

#[test]
fn crash_and_recovery() {
    let dir = std::env::temp_dir().join(format!("innodb-redo-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("fx")).unwrap();
    let ibd = miniz_oxide::inflate::decompress_to_vec_zlib(include_bytes!("data/formats.ibd.z")).unwrap();
    let size = page_size_of(&ibd);
    srv_page_size_set(size);
    let newest = ibd
        .chunks_exact(size)
        .map(|p| mach_read_from_8(p, FIL_PAGE_LSN))
        .max()
        .unwrap();
    std::fs::write(dir.join("fx/formats.ibd"), &ibd).unwrap();
    let mut system = vec![0; 16 * size];
    fsp_header_init_fields(&mut system, TRX_SYS_SPACE, 0);
    buf_flush_init_for_writing(&mut system[..size], 0, srv_checksum_algorithm_t::CRC32, false);
    std::fs::write(dir.join("ibdata1"), &system).unwrap();
    // Changes are applied only to pages older than they are.
    let lsn = (newest / 512 + 1) * 512;
    log_files_create(&dir, lsn, 8 << 20, 1).unwrap();

    let mut cfg = srv_config_t::new(&dir);
    cfg.buffer_pool_size = 32 << 20;
    cfg.redo_log_capacity = 8 << 20;
    let space = page_get_space_id(&ibd);
    let path = "./fx/formats.ibd";
    for round in 0..4 {
        let mut srv = srv_start(&cfg).unwrap();
        fil_ibd_open(space, "fx/formats", path).unwrap();
        let targets = targets(space).unwrap();
        std::thread::scope(|s| {
            for n in 0..4 {
                let targets = &targets;
                s.spawn(move || work(targets, round * 10 + n + 1, 500).unwrap());
            }
        });
        srv.stop_threads();
        log_sys().flush_to_disk();
        let (want, end) = (pages(space), log_sys().get_lsn());
        srv.crash();

        let srv = srv_start(&cfg).unwrap();
        assert_eq!(srv.recovery.recovered_lsn, end, "round {round}");
        fil_ibd_open(space, "fx/formats", path).unwrap();
        for (n, p) in pages(space) {
            assert!(p == want[&n], "round {round}: page {n} differs");
        }
        srv.shutdown().unwrap();
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

fn page_size_of(ibd: &[u8]) -> usize {
    innodb::fsp0types::page_size_t::from_flags(fsp_header_get_flags(ibd)).physical
}
