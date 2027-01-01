//! Transactions: rollback of rows, statements and whole transactions, purge, and what a crash leaves.

mod common;

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;

use common::engine::*;
use common::pages::random;
use common::rows::*;
use common::tree::validate;
use innodb::db0err::*;
use innodb::dict0dict::dict_sys;
use innodb::dict0mem::*;
use innodb::fil0fil::*;
use innodb::log0log::*;
use innodb::trx0purge::*;
use innodb::trx0sys::*;
use innodb::trx0trx::*;

type Model = BTreeMap<i32, (i32, usize)>;

/// Both indexes have the rows of the model, and no others.
fn check(table: &std::sync::Arc<dict_table_t>, model: &Model) {
    validate(table);
    let mut s = Session::new(table);
    let rows = s.read(i32::MIN, i32::MAX).unwrap();
    let want: Vec<_> = model.iter().map(|(k, v)| (*k, v.0, v.1)).collect();
    assert!(rows == want, "{} rows, {} in the model", rows.len(), want.len());
    let none = innodb::lock0lock::LOCK_NONE;
    let mut by_a = s.select(true, i32::MIN, i32::MAX, none, Default::default()).unwrap();
    by_a.sort();
    assert!(by_a.iter().map(|r| (r.0, r.1)).eq(want.iter().map(|r| (r.0, r.1))));
}

/// One change at random by the session; the model follows.
fn step(s: &mut Session, r: &mut u64, model: &mut Model) {
    let k = random(r) as i32 % 300;
    let len = match random(r) % 10 {
        0..8 => random(r) % 100,
        8 => 2000 + random(r) % 8000,
        _ => random(r) % 60_000,
    };
    let a = random(r) as i32 % 50;
    match random(r) % 10 {
        0..5 => {
            let r = s.insert((k, a, len));
            match model.entry(k) {
                Entry::Occupied(_) => assert_eq!(r, Err(dberr_t::DB_DUPLICATE_KEY)),
                Entry::Vacant(v) => {
                    r.unwrap();
                    v.insert((a, len));
                }
            }
        }
        5 | 6 => {
            let set = (random(r) % 2 == 0).then_some(len);
            let n = s.update(k, k + 3, 7, 0, set).unwrap();
            let mut rows = model.range_mut(k..=k + 3);
            rows.by_ref().for_each(|(_, v)| *v = (v.0 + 7, set.unwrap_or(v.1)));
            assert_eq!(n, model.range(k..=k + 3).count());
        }
        7 => {
            // The key changes: another record. It may be taken, and then the whole statement comes to nothing.
            let to = k + 1 + random(r) as i32 % 20;
            let r = s.update(k, k, 1, to - k, Some(len));
            match (model.get(&k).copied(), model.contains_key(&to)) {
                (None, _) => assert_eq!(r, Ok(0)),
                (Some(_), true) => assert_eq!(r, Err(dberr_t::DB_DUPLICATE_KEY)),
                (Some(v), false) => {
                    assert_eq!(r, Ok(1));
                    model.remove(&k);
                    model.insert(to, (v.0 + 1, len));
                }
            }
        }
        _ => {
            let n = s.delete(k, k + 2).unwrap();
            let gone: Vec<_> = model.range(k..=k + 2).map(|m| *m.0).collect();
            assert_eq!(n, gone.len());
            gone.iter().for_each(|k| {
                model.remove(k);
            });
        }
    }
}

#[test]
fn rollback_purge_and_crash() {
    let env = |n: &str, d| std::env::var(n).map_or(d, |v| v.parse().unwrap());
    let dir = TestDir::new("trx", env("INNODB_TEST_PAGE_SIZE", 16384));
    let mut seed = env("INNODB_TEST_SEED", 1) as u64;
    let r = &mut seed;
    let mut srv = dir.start();
    srv.rollback_recovered(&dir.cfg).unwrap();
    let mut t = create_rows_table(50, false);
    let roots = (t.indexes[0].page, t.indexes[1].page);
    let mut model = Model::new();
    for round in 0..6 {
        let mut s = Session::new(&t);
        for _ in 0..40 {
            s.begin(REPEATABLE_READ);
            let before = model.clone();
            let mut at_savepoint = None;
            for i in 0..random(r) % 25 {
                step(&mut s, r, &mut model);
                if i == 5 {
                    s.trx.savepoint("s", 0).unwrap();
                    at_savepoint = Some(model.clone());
                }
            }
            if let Some(m) = at_savepoint.filter(|_| random(r) % 3 == 0) {
                s.trx.rollback_to_savepoint("s").unwrap();
                model = m;
            }
            if random(r) % 3 == 0 {
                s.rollback();
                model = before;
            } else {
                s.commit();
            }
        }
        check(&t, &model);
        if round % 2 == 0 {
            // A view that is older than some changes keeps their old versions.
            let mut old = Session::new(&t);
            old.begin(REPEATABLE_READ);
            let seen = old.read(0, 400).unwrap();
            for _ in 0..30 {
                step(&mut s, r, &mut model);
            }
            purge_sys().purge_all().unwrap();
            assert_eq!(old.read(0, 400).unwrap(), seen);
            old.commit();
            purge_sys().purge_all().unwrap();
            for i in &t.indexes {
                assert_eq!(n_records(i), model.len(), "records of {}", i.name);
            }
            assert_eq!(trx_sys().rseg_history_len.load(std::sync::atomic::Ordering::Relaxed), 0);
            check(&t, &model);
        }
        // A transaction in the middle when the server stops
        s.begin(REPEATABLE_READ);
        let committed = model.clone();
        for _ in 0..30 {
            step(&mut s, r, &mut model);
        }
        model = committed;
        log_sys().flush_to_disk();
        s.trx.forget();
        srv.crash();
        srv = dir.start();
        fil_ibd_open(50, "t/rows50", "./t/rows50.ibd").unwrap();
        if round == 1 {
            // A table that only MySQL can change: its transaction waits for the next start.
            dict_sys().set_loader(Some(Box::new(|_| Err(dberr_t::DB_UNSUPPORTED))));
            let (_, mut stuck) = srv.rollback_recovered(&dir.cfg).unwrap();
            let only = stuck.pop().unwrap();
            assert!(stuck.is_empty() && only.table_id == 50);
            srv.keep(only.trx);
            srv.shutdown().unwrap();
            srv = dir.start();
            fil_ibd_open(50, "t/rows50", "./t/rows50.ibd").unwrap();
        }
        t = rows_table(50, roots, false);
        assert_eq!(srv.n_recovered(), 1);
        srv.rollback_recovered(&dir.cfg).unwrap();
        check(&t, &model);
    }
    purge_sys().purge_all().unwrap();
    check(&t, &model);
    drop(t);
    srv.shutdown().unwrap();
}
