//! Many sessions at once: amounts moved between rows, so that the sum never changes for anyone who looks, while deadlocks
//! are resolved, a purge thread works, and the server stops in the middle.

mod common;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::*};
use std::time::Duration;

use common::engine::*;
use common::pages::random;
use common::rows::*;
use common::tree::validate;
use innodb::db0err::*;
use innodb::fil0fil::*;
use innodb::lock0lock::*;
use innodb::trx0purge::*;
use innodb::trx0trx::*;

const ROWS: i32 = 60;
const THREADS: u64 = 6;

fn sum(s: &mut Session, by_a: bool) -> DbResult<i64> {
    let rows = s.select(by_a, i32::MIN, i32::MAX, LOCK_NONE, SELECT_ORDINARY)?;
    Ok(rows.iter().map(|r| r.1 as i64).sum())
}

/// Moves an amount from one row to another, or between a new row and an old one; `Err` if it has to be begun anew.
fn transfer(s: &mut Session, r: &mut u64) -> DbResult<()> {
    let level = [READ_COMMITTED, REPEATABLE_READ, SERIALIZABLE][random(r) % 3];
    s.begin(level);
    let (from, to) = (random(r) as i32 % ROWS, random(r) as i32 % ROWS);
    let n = random(r) as i32 % 100;
    let len = [None, Some(10), Some(9000), Some(40_000)][random(r) % 4];
    if from == to {
        return Ok(());
    }
    let extra = 1000 + random(r) as i32 % 500;
    let taken = s.select(false, extra, extra, LOCK_X, SELECT_ORDINARY)?;
    if let Some(row) = taken.first() {
        // A row beside the others goes, and what it had goes to one of them.
        s.delete(extra, extra)?;
        s.update(to, to, row.1, 0, None)?;
    } else if random(r) % 3 == 0 {
        match s.insert((extra, n, len.unwrap_or(0))) {
            // No lock keeps others from a row that is not there: one of them was faster.
            Err(dberr_t::DB_DUPLICATE_KEY) if level == READ_COMMITTED => {
                s.rollback();
                return Err(dberr_t::DB_DEADLOCK);
            }
            done => done?,
        }
        s.update(from, from, -n, 0, None)?;
    }
    s.update(from, from, -n, 0, len)?;
    s.update(to, to, n, 0, None)?;
    if level > READ_COMMITTED {
        assert_eq!(sum(s, false)?, sum(s, true)?, "in one view");
    }
    Ok(())
}

#[test]
fn money_stays() {
    let env = |n: &str, d| std::env::var(n).map_or(d, |v| v.parse().unwrap());
    let mut dir = TestDir::new("trx_threads", env("INNODB_TEST_PAGE_SIZE", 16384));
    let seed = env("INNODB_TEST_SEED", 1) as u64;
    dir.cfg.purge = true;
    let mut srv = dir.start();
    srv.rollback_recovered(&dir.cfg).unwrap();
    let mut t = create_rows_table(60, false);
    let roots = (t.indexes[0].page, t.indexes[1].page);
    let mut s = Session::new(&t);
    (0..ROWS).for_each(|k| s.insert((k, 1000, 0)).unwrap());
    let total = ROWS as i64 * 1000;
    let (deadlocks, done) = (AtomicUsize::new(0), AtomicUsize::new(0));
    for round in 0..3 {
        let stop = AtomicBool::new(false);
        // The sessions of the last round are left in the middle of what they do.
        let left: Vec<_> = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..THREADS)
                .map(|n| {
                    let (t, stop, deadlocks, done) = (&t, &stop, &deadlocks, &done);
                    scope.spawn(move || {
                        let mut r = seed * 1000 + round * 100 + n + 1;
                        let mut s = Session::new(t);
                        s.trx.lock_wait_timeout = Duration::from_secs(3);
                        while !stop.load(Relaxed) {
                            match transfer(&mut s, &mut r) {
                                Ok(()) if random(&mut r) % 5 > 0 => {
                                    s.commit();
                                    done.fetch_add(1, Relaxed);
                                }
                                Ok(()) => s.rollback(),
                                Err(dberr_t::DB_DEADLOCK) => {
                                    deadlocks.fetch_add(1, Relaxed);
                                    assert!(!s.trx.is_started());
                                }
                                // Those that are left in the middle keep their locks.
                                Err(dberr_t::DB_LOCK_WAIT_TIMEOUT) if stop.load(Relaxed) => s.rollback(),
                                Err(e) => panic!("{e}"),
                            }
                        }
                        let _ = transfer(&mut s, &mut r);
                        s
                    })
                })
                .collect();
            let mut looks = Session::new(&t);
            for _ in 0..60 {
                assert_eq!(sum(&mut looks, false), Ok(total));
                assert_eq!(sum(&mut looks, true), Ok(total));
                std::thread::sleep(Duration::from_millis(5));
            }
            stop.store(true, Relaxed);
            threads.into_iter().map(|t| t.join().unwrap()).collect()
        });
        for mut s in left {
            s.trx.forget();
        }
        innodb::log0log::log_sys().flush_to_disk();
        srv.crash();
        srv = dir.start();
        fil_ibd_open(60, "t/rows60", "./t/rows60.ibd").unwrap();
        t = rows_table(60, roots, false);
        let n = srv.n_recovered();
        srv.rollback_recovered(&dir.cfg).unwrap();
        let mut s = Session::new(&t);
        assert_eq!((sum(&mut s, false), sum(&mut s, true)), (Ok(total), Ok(total)));
        validate(&t);
        eprintln!("{done:?} done, {deadlocks:?} deadlocks, {n} rolled back at the start");
    }
    let n = Session::new(&t).read(i32::MIN, i32::MAX).unwrap().len();
    // The purge thread may be at it, too.
    purge_sys().purge_all().unwrap();
    purge_sys().purge_all().unwrap();
    assert!(t.indexes.iter().all(|i| n_records(i) == n));
    validate(&t);
    drop(t);
    srv.shutdown().unwrap();
}
