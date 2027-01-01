//! A data directory from the first start on: made with its dictionary in `mysql.ibd`, used, left in the middle of a transaction and
//! opened again. Each step is a process of its own, as a server is; this test starts itself for them.

use dd::bootstrapper::{Ddse, init};
use ha_innodb::*;
use handler::*;
use session::Thd;
use sql::mdl::MdlType;
use sql::sql_base::{OpenedTable, close_table, open_table};
use sql::table::TableName;
use sql::{execute_query, handler::ha_initialize_handlerton};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

const STEP: &str = "HA_INNODB_TEST_STEP";
const DIR: &str = "HA_INNODB_TEST_DIR";

fn start(initialize: bool) -> Arc<InnobaseHton> {
    sql::transaction::init();
    let mut cfg = innodb_init_params();
    cfg.buffer_pool_size = 32 << 20;
    cfg.redo_log_capacity = 16 << 20;
    innodb::univ::srv_page_size_set(16384);
    charsets_init();
    let hton = InnobaseHton::start(&cfg).unwrap();
    ha_initialize_handlerton(hton.clone());
    let (tablespaces, later_tablespaces) = predefined_tablespaces(&cfg);
    let ddse = Ddse {
        engine: hton.clone(),
        tablespaces,
        later_tablespaces,
        execute_query: &execute_query,
    };
    assert!(init(Path::new("."), initialize, &ddse).is_ok());
    let find = |id| dd::cache::dictionary().table_by_se_private_id("InnoDB", id);
    hton.dict_recover(&cfg, find, &[]).unwrap();
    hton
}

fn run(thd: &mut Thd, statements: &[&str]) {
    for text in statements {
        thd.set_time();
        let done = execute_query(thd, text);
        assert!(done.is_ok(), "{text}: {:?}", thd.da().error().map(|e| e.mysql_errno));
    }
}

/// The rows of a table of whole numbers
fn rows(thd: &mut Thd, table_name: &str) -> Vec<Vec<Option<i64>>> {
    let name = TableName {
        db: "test".into(),
        table_name: table_name.into(),
    };
    let Ok(OpenedTable::Table(mut t)) = open_table(thd, &name, MdlType::SharedRead) else {
        panic!("{table_name} is not there");
    };
    t.use_all_columns();
    t.file.store_lock(thd, ThrLockType::Read);
    t.ha_external_lock(thd, ExternalLock::Read).unwrap();
    t.ha_rnd_init(thd, true).unwrap();
    let mut found = Vec::new();
    while t.ha_rnd_next(thd).is_ok() {
        let row = t.share.fields.iter().map(|f| {
            let is_null = f.is_null(&t.record[0]);
            (!is_null).then(|| f.val_int(thd, &t.record[0]).unwrap())
        });
        found.push(row.collect());
    }
    t.ha_rnd_end().unwrap();
    ha_commit_low(thd, false).unwrap();
    t.ha_external_lock(thd, ExternalLock::Unlock).unwrap();
    close_table(thd, t);
    sql::mdl::MdlContext::release_transactional_locks(thd);
    found
}

fn step(number: &str) {
    let hton = start(number == "1");
    let mut thd = Thd::new(8);
    let thd = &mut thd;
    let some = |rows: &[&[i64]]| -> Vec<Vec<Option<i64>>> {
        rows.iter().map(|r| r.iter().map(|n| Some(*n)).collect()).collect()
    };
    match number {
        "1" => {
            run(
                thd,
                &[
                    "create database test",
                    "use test",
                    "create table a (id int auto_increment primary key, n int, key(n)) engine=innodb",
                    "insert into a(n) values (5),(6),(7)",
                    "create table b (x int) engine=innodb row_format=redundant",
                    "insert into b values (1),(null)",
                    "begin",
                    "insert into a(n) values (8)",
                    "savepoint s",
                    "insert into a values (50, 9)",
                    "rollback to s",
                    "commit",
                    "begin",
                    "insert into b values (3)",
                ],
            );
            // Its log is on the disk, but it is not committed: the process just ends.
            hton.flush_logs().unwrap();
            std::process::exit(0);
        }
        "2" => {
            run(thd, &["use test"]);
            assert_eq!(rows(thd, "a"), some(&[&[1, 5], &[2, 6], &[3, 7], &[4, 8]]));
            assert_eq!(rows(thd, "b"), [[Some(1)], [None]]);
            // The rolled back row has used up the numbers to 50.
            run(
                thd,
                &["insert into a(n) values (1)", "rename table b to c", "truncate table c"],
            );
            session::GLOBAL.innodb_fast_shutdown.set(0);
        }
        _ => {
            run(thd, &["use test"]);
            assert_eq!(rows(thd, "a").last(), Some(&vec![Some(51), Some(1)]));
            assert!(rows(thd, "c").is_empty());
            // A view has a row among the tables of the dictionary, but no tablespace.
            let of_view = ["create view v as select n from a", "drop view v"];
            run(thd, &of_view);
            run(thd, &[of_view[0], "drop table a", "drop database test"]);
        }
    }
    ha_close_connection(thd);
    hton.shutdown().unwrap();
}

#[test]
fn a_directory_is_made_and_opened_again() {
    if let (Ok(number), Ok(dir)) = (std::env::var(STEP), std::env::var(DIR)) {
        std::env::set_current_dir(dir).unwrap();
        return step(&number);
    }
    let dir: PathBuf = Path::new(env!("CARGO_TARGET_TMPDIR")).join("ha_innodb-restart");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    for number in ["1", "2", "3"] {
        let mut child = Command::new(std::env::current_exe().unwrap());
        child.args(["a_directory_is_made_and_opened_again", "--exact", "--nocapture"]);
        let done = child.env(STEP, number).env(DIR, &dir).output().unwrap();
        assert!(
            done.status.success(),
            "step {number}: {}",
            String::from_utf8_lossy(&done.stderr)
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}
