//! The buffer pool under many threads, with far more pages than frames, against a count kept beside it; then what a
//! crash can do to the file.

use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::*};

use innodb::buf0buf::*;
use innodb::buf0checksum::*;
use innodb::buf0dblwr::*;
use innodb::buf0flu::*;
use innodb::db0err::*;
use innodb::fil0fil::*;
use innodb::fil0types::*;
use innodb::mach0data::*;
use innodb::sync0rw::*;
use innodb::univ::*;

const PAGE: usize = 4096;
const N_PAGES: u32 = 2000;
const SPACE: space_id_t = 5;
const THREADS: u64 = 8;
const STEPS: u64 = 15000;
/// Two places in the page that always hold the same number
const A: usize = 100;
const B: usize = PAGE - 100;

static FLUSHED: AtomicU64 = AtomicU64::new(0);

fn write_log(lsn: lsn_t) {
    FLUSHED.fetch_max(lsn, SeqCst);
}

fn id(page_no: u32) -> page_id_t {
    page_id_t::new(SPACE, page_no)
}

fn start(dir: &Path, bytes: usize) -> &'static buf_pool_t {
    fil_init(dir, 100);
    let space = fil_space_create("t", SPACE, 0, FIL_TYPE_TABLESPACE).unwrap();
    fil_node_create(&space, "./t.ibd", N_PAGES);
    buf_pool_init(bytes, dblwr_t::open(dir).unwrap(), write_log).unwrap()
}

fn stop() {
    buf_pool().flush_sync(lsn_t::MAX);
    buf_pool_free();
    fil_close_all_files();
}

fn random(seed: &mut u64) -> u32 {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    (*seed >> 33) as u32
}

fn worker(pool: &'static buf_pool_t, seed: u64, lsn: &Mutex<lsn_t>, model: &[AtomicU64]) {
    let mut r = seed;
    let mut last = None;
    for _ in 0..STEPS {
        // Every other access goes to a few pages, which have to be fought for.
        let n = random(&mut r) % if random(&mut r) % 2 == 0 { 20 } else { N_PAGES };
        let kind = random(&mut r) % 8;
        if kind < 3 {
            let mut g = if kind == 0 {
                let mut g = pool.page_get(id(n), RW_SX_LATCH).unwrap();
                let before = mach_read_from_8(g.data(), A);
                g.upgrade_to_x();
                assert_eq!(before, mach_read_from_8(g.data(), A));
                g
            } else {
                pool.page_get(id(n), RW_X_LATCH).unwrap()
            };
            let p = g.data_mut();
            let v = mach_read_from_8(p, A) + 1;
            mach_write_to_8(p, A, v);
            mach_write_to_8(p, B, v);
            model[n as usize].fetch_add(1, Relaxed);
            g.modify_clock_inc();
            last = Some((n, v, g.hint()));
            let mut l = lsn.lock().unwrap();
            let from = *l;
            *l += 10;
            g.note_modification(from, *l);
        } else {
            let g = pool.page_get(id(n), RW_S_LATCH).unwrap();
            assert_eq!(g.id(), id(n));
            assert_eq!(page_get_page_id(g.data()), id(n));
            assert_eq!(mach_read_from_8(g.data(), A), mach_read_from_8(g.data(), B));
        }
        if let Some((n, v, hint)) = last
            && let Some(g) = pool.page_optimistic_get(id(n), RW_S_LATCH, hint)
        {
            assert_eq!(
                mach_read_from_8(g.data(), A),
                v,
                "the clock stood still, the page did not"
            );
        }
    }
}

/// The pages of a tablespace are given up again and again while another thread writes them.
fn drop_while_flushing(pool: &'static buf_pool_t) {
    let done = AtomicBool::new(false);
    std::thread::scope(|s| {
        s.spawn(|| {
            while !done.load(Relaxed) {
                pool.flush_lists(usize::MAX, lsn_t::MAX);
            }
        });
        for round in 0..1500 {
            for n in 10..40 {
                let mut g = pool.page_get(id(n), RW_X_LATCH).unwrap();
                g.data_mut()[200] ^= 1;
                let lsn = (1 << 41) + round * 100 + n as u64;
                g.note_modification(lsn, lsn + 1);
            }
            pool.LRU_remove_pages(SPACE);
        }
        done.store(true, Relaxed);
    });
    assert_eq!((pool.n_dirty(), pool.LRU_validate()), (0, 0));
}

fn rss() -> usize {
    let s = std::fs::read_to_string("/proc/self/statm").unwrap();
    s.split(' ').nth(1).unwrap().parse::<usize>().unwrap() * 4096
}

#[test]
fn many_threads_and_torn_pages() {
    srv_page_size_set(PAGE);
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("buf-pool");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("t.ibd");
    let file = File::create_new(&path).unwrap();
    for n in 0..N_PAGES {
        let mut p = vec![0; PAGE];
        mach_write_to_4(&mut p, FIL_PAGE_OFFSET, n);
        mach_write_to_4(&mut p, FIL_PAGE_SPACE_ID, SPACE);
        buf_flush_init_for_writing(&mut p, 1, srv_checksum_algorithm_t::CRC32, false);
        file.write_all_at(&p, n as u64 * PAGE as u64).unwrap();
    }

    let pool = start(&dir, 700 * PAGE);
    let cleaner = buf_flush_page_cleaner::start(pool).unwrap();
    let lsn = Mutex::new(8204);
    let model: Vec<_> = (0..N_PAGES).map(|_| AtomicU64::new(0)).collect();
    std::thread::scope(|s| {
        for t in 0..THREADS {
            let (lsn, model) = (&lsn, &model);
            s.spawn(move || worker(pool, 77 + t, lsn, model));
        }
        for _ in 0..20 {
            pool.LRU_validate();
            cleaner.request_sync(*lsn.lock().unwrap());
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    });
    cleaner.stop();
    assert!(pool.LRU_validate() <= 700);
    assert!(
        pool.stat.n_pages_read.load(Relaxed) > N_PAGES as u64,
        "nothing was evicted"
    );
    stop();

    let on_disk = |n: u32| {
        let mut p = vec![0; PAGE];
        file_read(&path, n, &mut p);
        p
    };
    for n in 0..N_PAGES {
        let p = on_disk(n);
        assert!(!buf_page_is_corrupted(&p, srv_checksum_algorithm_t::CRC32), "page {n}");
        let v = model[n as usize].load(Relaxed);
        assert_eq!((mach_read_from_8(&p, A), mach_read_from_8(&p, B)), (v, v), "page {n}");
        assert!(
            mach_read_from_8(&p, FIL_PAGE_LSN) <= FLUSHED.load(SeqCst).max(1),
            "page {n} is ahead of the log"
        );
    }

    // One page is torn and one never got written; both have a copy. A third is damaged where no copy helps.
    let mut flushed = Vec::new();
    let pool = start(&dir, 700 * PAGE);
    for n in [3, 4] {
        let mut g = pool.page_get(id(n), RW_X_LATCH).unwrap();
        g.data_mut()[200] ^= 1;
        g.note_modification(1 << 40, (1 << 40) + 1);
    }
    stop();
    for n in [3, 4] {
        flushed.push(on_disk(n));
    }
    file.write_all_at(&[0x55; PAGE / 2], 3 * PAGE as u64 + PAGE as u64 / 2)
        .unwrap();
    file.write_all_at(&[0; PAGE], 4 * PAGE as u64).unwrap();
    file.write_all_at(&[0x55; 8], 5 * PAGE as u64 + 300).unwrap();
    // The copy of page 5 in the doublewrite files is damaged too, wherever it is.
    let copies = Pages::load(&dir).unwrap();
    assert!(!copies.is_empty());
    let pool = start(&dir, 700 * PAGE);
    for id in [0, 1] {
        damage_copies(&dir.join(format!("#ib_{PAGE}_{id}.dblwr")), 5);
    }
    let copies = Pages::load(&dir).unwrap();
    assert_eq!(copies.recover(&fil_space_get(SPACE).unwrap()), Ok(2));
    assert_eq!((on_disk(3), on_disk(4)), (flushed[0].clone(), flushed[1].clone()));
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                for _ in 0..50 {
                    let r = pool.page_get(id(5), RW_S_LATCH);
                    assert_eq!(r.err(), Some(dberr_t::DB_CORRUPTION));
                    assert!(pool.page_get(id(3), RW_S_LATCH).is_ok());
                    assert_eq!(pool.page_get(id(N_PAGES), RW_S_LATCH).err(), Some(dberr_t::DB_ERROR));
                }
            });
        }
    });
    // A new page in the frame of an old one
    drop(pool.page_create(page_id_t::new(6, 0)).unwrap());
    pool.LRU_remove_pages(6);
    drop_while_flushing(pool);
    stop();

    // A large pool costs what is in it.
    let before = rss();
    let pool = start(&dir, 4 << 30);
    drop(pool.page_get(id(1), RW_S_LATCH).unwrap());
    let grown = rss() - before;
    assert!(grown < 16 << 20, "4 GiB of empty pool take {grown} bytes");
    stop();
    std::fs::remove_dir_all(&dir).unwrap();
}

fn file_read(path: &Path, n: u32, buf: &mut [u8]) {
    let f = File::open(path).unwrap();
    f.read_exact_at(buf, n as u64 * buf.len() as u64).unwrap();
}

fn damage_copies(path: &Path, page_no: u32) {
    let f = File::options().read(true).write(true).open(path).unwrap();
    let mut p = vec![0; PAGE];
    for i in 0..f.metadata().unwrap().len() / PAGE as u64 {
        f.read_exact_at(&mut p, i * PAGE as u64).unwrap();
        if page_get_page_no(&p) == page_no {
            f.write_all_at(&[0x55; 8], i * PAGE as u64 + 300).unwrap();
        }
    }
}
