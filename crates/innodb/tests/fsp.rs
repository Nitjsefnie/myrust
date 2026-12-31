//! Segments that take and give back pages at random, against a model; then a crash, and recovery must make the same pages.

mod common;

use std::collections::BTreeSet;

use common::engine::*;
use common::pages::random;
use innodb::fil0fil::*;
use innodb::fsp0fsp::*;
use innodb::fsp0types::*;
use innodb::log0log::*;
use innodb::mtr0mtr::*;
use innodb::sync0rw::*;
use innodb::univ::*;

struct Segment {
    header: page_no_t,
    pages: BTreeSet<page_no_t>,
}

const HEADER: usize = 100;

fn header(mtr: &mut mtr_t, space: space_id_t, s: &Segment) -> ptr_t {
    let b = mtr.page_get(page_id_t::new(space, s.header), RW_X_LATCH).unwrap();
    ptr_t::new(b, HEADER)
}

#[test]
fn segments() {
    let dir = TestDir::new("fsp", 16384);
    let srv = dir.start();
    let space = create_space(77, "./t/fsp.ibd");
    let mut segments: Vec<Segment> = Vec::new();
    let mut r = 5u64;
    for step in 0..12000 {
        log_sys().free_check();
        let mut mtr = mtr_t::start();
        let n = segments.len();
        // Mostly growth at first, mostly shrinking later
        let grow = random(&mut r) % 100 < if step < 8000 { 75 } else { 25 };
        match random(&mut r) % 200 {
            0..2 if n < 6 => {
                let b = fseg_create_general(&mut mtr, 77, None, HEADER, false).unwrap();
                let header = mtr.id(b).page_no;
                segments.push(Segment {
                    header,
                    pages: [header].into(),
                });
            }
            2 if n > 3 => {
                let s = segments.swap_remove(random(&mut r) % n);
                loop {
                    let h = header(&mut mtr, 77, &s);
                    let end = fseg_free_step(&mut mtr, h).unwrap();
                    mtr.restart();
                    if end {
                        break;
                    }
                }
            }
            _ if n == 0 => (),
            _ if grow => {
                let s = &mut segments[random(&mut r) % n.min(2)];
                let h = header(&mut mtr, 77, s);
                let near = *s.pages.iter().nth(random(&mut r) % s.pages.len()).unwrap();
                let (hint, direction) = match random(&mut r) % 4 {
                    0 => (near + 1, FSP_UP),
                    1 => (near.saturating_sub(1), FSP_DOWN),
                    _ => (near + 1, FSP_NO_DIR),
                };
                let reserved = fsp_reserve_free_extents(&mut mtr, 77, 1, FSP_NORMAL, 1).unwrap();
                let b = fseg_alloc_free_page_general(&mut mtr, h, hint, direction, true).unwrap();
                fil_space_release_free_extents(&space, reserved);
                assert!(s.pages.insert(mtr.id(b).page_no));
            }
            _ => {
                let s = &mut segments[random(&mut r) % n];
                let h = header(&mut mtr, 77, s);
                let page = *s.pages.iter().nth(random(&mut r) % s.pages.len()).unwrap();
                if page != s.header {
                    fseg_free_page(&mut mtr, h, page).unwrap();
                    s.pages.remove(&page);
                }
            }
        }
        mtr.commit();
        if step % 1000 == 999 {
            fsp_validate(&space).unwrap();
        }
    }
    let check = |space: &std::sync::Arc<fil_space_t>| {
        fsp_validate(space).unwrap();
        let mut used: BTreeSet<page_no_t> = BTreeSet::new();
        for s in &segments {
            let mut mtr = mtr_t::start();
            let h = header(&mut mtr, 77, s);
            let h = fseg_header_read(mtr.page(h.b), h.o);
            drop(mtr);
            let (reserved, n) = fseg_n_reserved_pages(&pool(), h).unwrap();
            assert!(reserved >= n);
            // Pages lent by the tablespace: descriptor and bitmap page of an extent
            let lent = n - s.pages.len() as u32;
            assert!(
                lent % 2 == 0 && lent <= 8,
                "{n} pages used, {} given out",
                s.pages.len()
            );
            used.extend(&s.pages);
        }
        for p in 0..space.size() {
            let free = fseg_page_is_free(&pool(), 77, p).unwrap();
            assert!(!used.contains(&p) || !free, "page {p} is in use and free");
        }
    };
    check(&space);
    assert!(space.size() > 1000);
    let want = all_pages(77);
    log_sys().flush_to_disk();
    srv.crash();
    let srv = dir.start();
    let space = fil_ibd_open(77, "t/fsp", "./t/fsp.ibd").unwrap();
    for (n, p) in all_pages(77) {
        assert!(p == want[&n], "page {n} differs");
    }
    check(&space);
    // Everything goes back.
    for s in &segments {
        let mut mtr = mtr_t::start();
        while {
            let h = header(&mut mtr, 77, s);
            !fseg_free_step(&mut mtr, h).unwrap()
        } {
            mtr.restart();
        }
    }
    fsp_validate(&space).unwrap();
    srv.shutdown().unwrap();
}
