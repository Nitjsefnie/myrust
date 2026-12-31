//! What three sessions see of each other's transactions, statement by statement as MySQL answered (`data/trx.tsv`, made by
//! `tools/innodb_trx_cases.py`): rows by isolation level, and which locks are in the way.

mod common;

use common::engine::*;
use common::rows::*;
use innodb::db0err::*;
use innodb::lock0lock::*;
use innodb::trx0trx::*;

const LEVELS: [isolation_level_t; 4] = [READ_UNCOMMITTED, READ_COMMITTED, REPEATABLE_READ, SERIALIZABLE];

fn shown(r: DbResult<Vec<Row>>) -> String {
    match r {
        Ok(rows) => {
            let rows: Vec<_> = rows.iter().map(|r| format!("{}:{}", r.0, r.1)).collect();
            rows.join(" ")
        }
        Err(dberr_t::DB_DUPLICATE_KEY) => "DUPLICATE".into(),
        Err(dberr_t::DB_LOCK_WAIT_TIMEOUT) => "TIMEOUT".into(),
        Err(dberr_t::DB_LOCK_NOWAIT) => "NOWAIT".into(),
        Err(e) => e.to_string(),
    }
}

#[test]
fn as_mysql() {
    let dir = TestDir::new("trx_cases", 16384);
    let srv = dir.start();
    let path = std::env::var("INNODB_TEST_CASES");
    let cases = match &path {
        Ok(p) => std::fs::read_to_string(p).unwrap(),
        Err(_) => include_str!("data/trx.tsv").to_string(),
    };
    let (mut sessions, mut holder) = (Vec::new(), None);
    let mut wrong = Vec::new();
    let mut bad_case = "";
    for line in cases.lines() {
        let f: Vec<_> = line.split('\t').collect();
        let num: Vec<i32> = f[3].split(',').filter_map(|n| n.parse().ok()).collect();
        if f[2] == "new" {
            let t = create_rows_table(100 + f[0].parse::<u32>().unwrap(), num[0] == 1);
            let mut h = Session::new(&t);
            for k in (10..=100).step_by(10) {
                h.insert((k, if num[0] == 1 { k / 10 } else { k / 20 }, 0)).unwrap();
            }
            // Sees the table as it is now: MySQL's did so for the sake of purge.
            h.begin(REPEATABLE_READ);
            h.read(0, 0).unwrap();
            holder = Some(h);
            sessions = (0..3).map(|_| Session::new(&t)).collect();
            continue;
        }
        if bad_case == f[0] {
            // Nothing is as it should be after the first difference.
            continue;
        }
        let s: &mut Session = &mut sessions[f[1].parse::<usize>().unwrap()];
        let none = |r: DbResult<()>| r.map(|()| Vec::new());
        let got = match f[2] {
            "begin" => {
                s.begin(LEVELS[num[0] as usize]);
                Ok(Vec::new())
            }
            "COMMIT" => {
                s.commit();
                Ok(Vec::new())
            }
            "ROLLBACK" => {
                s.rollback();
                Ok(Vec::new())
            }
            // The server tells only engines that take part already, and rolls back the others wholly later.
            "SAVEPOINT s" if !s.trx.is_started() => Ok(Vec::new()),
            "ROLLBACK TO s" if s.trx.trx_savepoints.is_empty() => none(s.trx.rollback()),
            "SAVEPOINT s" => none(s.trx.savepoint("s", 0)),
            "ROLLBACK TO s" => none(s.trx.rollback_to_savepoint("s").map(|_| ())),
            "insert" => none(s.insert((num[0], num[1], 0))),
            "update" => none(s.update(num[0], num[1], num[2], 0, None).map(|_| ())),
            "delete" => none(s.delete(num[0], num[1]).map(|_| ())),
            name => {
                let (lock, sel) = match f[3].rsplit(',').next().unwrap() {
                    "plain" => (LOCK_NONE, SELECT_ORDINARY),
                    "share" => (LOCK_S, SELECT_NOWAIT),
                    "update" => (LOCK_X, SELECT_NOWAIT),
                    _ => (LOCK_X, SELECT_SKIP_LOCKED),
                };
                s.select(name == "select_a", num[0], num[1], lock, sel)
            }
        };
        let got = shown(got);
        if got != f[4] {
            wrong.push(format!("{line} but here {got}"));
            bad_case = f[0];
        }
    }
    drop((sessions, holder));
    assert!(wrong.is_empty(), "{} differ:\n{}", wrong.len(), wrong.join("\n"));
    srv.shutdown().unwrap();
}
