//! A data directory from the first start on: made with its dictionary in `mysql.ibd`, used, left in the middle of a transaction and
//! opened again. Each step is a process of its own, as a server is; this test starts itself for them.

use dd::DictionaryClient;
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
    hton.dict_recover(&cfg, find).unwrap();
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

/// The trees of a table, as CHECK TABLE looks at them.
fn check(thd: &mut Thd, table: &str) {
    let def = DictionaryClient::acquire_table(thd, "test", table)
        .ok()
        .flatten()
        .unwrap();
    let table = innodb::dict0dict::dict_sys()
        .open_on_id(def.se_private_id)
        .unwrap()
        .unwrap();
    for index in &table.indexes {
        innodb::btr0btr::btr_validate_index(index).unwrap();
    }
}

/// The tables whose serialized form lies in a file of a server that has stopped
fn texts_in(file: &Path) -> Vec<String> {
    let space = innodb::fil0fil::Datafile::open_read_only(file).unwrap();
    let all = innodb::dict0sdi::dict_sdi_read_all(&space, space.space_id)
        .unwrap()
        .unwrap();
    let tables = all
        .into_iter()
        .filter(|(typ, ..)| *typ == innodb::dict0sdi::SDI_TYPE_TABLE);
    let name = |json: Vec<u8>| {
        let json = String::from_utf8(json).unwrap();
        let (_, name) = json.split_once("\"name\":\"").unwrap();
        name.split('"').next().unwrap().to_owned()
    };
    tables.map(|(.., json)| name(json)).collect()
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
                    "create table p (id int primary key, n int) engine=innodb partition by hash(id) partitions 3",
                    "insert into p values (1,1),(2,2),(3,3)",
                    "create table l (id int primary key, c longtext, n bigint, key(c(40))) engine=innodb",
                    "insert into l values (1, concat('first', repeat('a', 9000)), 0), (2, repeat('b', 20000), 0)",
                    "begin",
                    "update l set c = 'short' where id = 1",
                    "rollback",
                    "create table i (id int primary key, a decimal(10,2), d datetime(3), t time(5), n int) engine=innodb",
                    "insert into i values (1, 5, '2020-01-01', '10:00:00', 7), (2, null, null, null, 8)",
                    "alter table i drop column a, drop column d, drop column t, algorithm=instant",
                    "create table r (id int primary key, n int, key(n)) engine=innodb row_format=redundant",
                    "insert into r values (1, 1)",
                    "truncate table r",
                    "insert into r values (10, 1), (11, null)",
                    "create table k (id int primary key, n int) engine=innodb",
                    "insert into k values (1, 1), (2, 2)",
                    "create index n on k (n)",
                    "begin",
                    "insert into a(n) values (8)",
                    "savepoint s",
                    "insert into a values (50, 9)",
                    "rollback to s",
                    "commit",
                    "begin",
                    "insert into b values (3)",
                    "insert into p values (4,4),(5,5),(6,6)",
                    "update p set n = 9 where id < 4",
                    "update l set c = 'short' where id = 1",
                ],
            );
            // Its log is on the disk, but it is not committed: the process just ends.
            hton.flush_logs(false).unwrap();
            std::process::exit(0);
        }
        "2" => {
            run(thd, &["use test"]);
            assert_eq!(rows(thd, "a"), some(&[&[1, 5], &[2, 6], &[3, 7], &[4, 8]]));
            assert_eq!(rows(thd, "b"), [[Some(1)], [None]]);
            let p = some(&[&[3, 3], &[1, 1], &[2, 2]]);
            assert_eq!(rows(thd, "p"), p, "what was not committed is gone from every partition");
            assert_eq!(rows(thd, "i"), some(&[&[1, 7], &[2, 8]]));
            run(
                thd,
                &["update l set n = length(c)", "create table m as select id, n from l"],
            );
            assert_eq!(rows(thd, "m"), some(&[&[1, 9005], &[2, 20000]]));
            assert_eq!(
                rows(thd, "r"),
                some(&[&[10, 1]])
                    .into_iter()
                    .chain([vec![Some(11), None]])
                    .collect::<Vec<_>>()
            );
            ["r", "k", "l"].iter().for_each(|t| check(thd, t));
            // The rolled back row has used up the numbers to 50.
            run(
                thd,
                &[
                    "insert into a(n) values (1)",
                    "rename table b to c",
                    "truncate table c",
                    "create table q (id int primary key) engine=innodb partition by range(id) (partition p0 values less than (5), \
                     partition p1 values less than (9), partition p2 values less than (20))",
                    "create table e0 (id int primary key) engine=innodb",
                    "create table e2 like e0",
                    "alter table q exchange partition p2 with table e2",
                    "alter table q exchange partition p0 with table e0",
                    "alter table q drop partition p0",
                ],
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
        if number == "2" {
            // MySQL can only alter a table whose serialized form is where it looks: in the first partition.
            let none: &[&str] = &[];
            let of = [
                ("p#p#p0", &["p"][..]),
                ("p#p#p1", none),
                ("q#p#p1", &["q"]),
                ("q#p#p2", none),
                ("e0", &["e0"]),
                ("e2", &["e2"]),
            ];
            for (file, tables) in of {
                assert_eq!(texts_in(&dir.join(format!("test/{file}.ibd"))), tables, "{file}");
            }
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}
