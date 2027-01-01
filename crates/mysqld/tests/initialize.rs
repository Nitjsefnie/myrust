// Copyright (c) 2026, Oracle and/or its affiliates.

//! `--initialize-insecure` with `--init-file`: the statements in MySQL's order, and what a statement that fails does.

use mysqld::auth::{Account, AclLookup};
use mysqld::sql_initialize::SystemScript;
use mysqld::{Server, ServerHooks, mysqld_main};
use protocol::{Dispatcher, Protocol, PsParam};
use session::{Thd, ThreadType};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

/// Takes every statement, and remembers it.
struct Accept(Arc<Mutex<Vec<(ThreadType, String)>>>);
impl Dispatcher for Accept {
    fn query(&self, thd: &mut Thd, _: &mut Protocol, query: &[u8], _: &[PsParam<'_>]) -> bool {
        let text = String::from_utf8_lossy(query).trim().to_string();
        self.0.lock().unwrap().push((thd.system_thread, text));
        thd.my_ok(0, 0, b"");
        false
    }
}

struct Scripts;
impl ServerHooks for Scripts {
    fn script(&self, script: SystemScript) -> &'static [u8] {
        match script {
            SystemScript::SystemTables => b"-- one\nCREATE TABLE a (b INT);\n\nCREATE TABLE c (d INT);\n",
            SystemScript::SysSchema => b"DELIMITER $$\nCREATE PROCEDURE p() BEGIN; END$$\n",
            _ => b"",
        }
    }
}

struct Nobody;
impl AclLookup for Nobody {
    fn find_acl_user(&self, _: &[u8], _: &[u8], _: &[u8]) -> Option<Account> {
        None
    }
}

/// A data directory that does not exist yet, and a file with statements.
fn paths(name: &str) -> (PathBuf, PathBuf) {
    let base = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let file = base.join("init.sql");
    std::fs::write(&file, "CREATE DATABASE test;\nCREATE DATABASE mtr;\n").unwrap();
    (base.join("data"), file)
}

#[test]
fn statements_come_in_the_order_of_mysql() {
    let (data, file) = paths("initialize");
    let args: Vec<Vec<u8>> = vec![
        "/bin/mysqld".into(),
        "--no-defaults".into(),
        "--initialize-insecure".into(),
        format!("--datadir={}", data.display()).into(),
        format!("--init-file={}", file.display()).into(),
    ];
    let seen = Arc::new(Mutex::new(Vec::new()));
    let server = Server {
        dispatcher: Box::new(Accept(seen.clone())),
        accounts: Box::new(Nobody),
        hooks: Box::new(Scripts),
    };
    assert_eq!(mysqld_main(&args, server), 0);
    let seen = seen.lock().unwrap();
    let texts: Vec<(bool, &str)> = seen
        .iter()
        .map(|(t, q)| (*t == ThreadType::ServerInitialize, q.as_str()))
        .collect();
    let grants = "INSERT IGNORE INTO mysql.global_grants VALUES ('root', 'localhost', ";
    let wanted = [
        (true, "SET @is_mysql_encrypted = 'N'"),
        (true, "USE mysql;"),
        (true, "-- one\nCREATE TABLE a (b INT);"),
        (true, "CREATE TABLE c (d INT);"),
        (true, "FLUSH PRIVILEGES"),
        (true, "CREATE USER root@localhost;"),
        (true, "GRANT ALL PRIVILEGES ON *.* TO root@localhost WITH GRANT OPTION;"),
        (true, "GRANT PROXY ON ''@'' TO 'root'@'localhost' WITH GRANT OPTION;"),
        (true, &format!("{grants}'AUDIT_ABORT_EXEMPT', 'Y');")),
        (true, &format!("{grants}'FIREWALL_EXEMPT', 'Y')")),
        (true, "CREATE PROCEDURE p() BEGIN; END"),
        (false, "CREATE DATABASE test;"),
        (false, "CREATE DATABASE mtr;"),
    ];
    assert_eq!(texts, wanted);
    let auto = std::fs::read_to_string(data.join("auto.cnf")).unwrap();
    assert!(auto.starts_with("[auto]\nserver-uuid=") && auto.len() == 56, "{auto}");
}

#[test]
fn a_statement_that_fails_ends_it() {
    let (data, file) = paths("refused");
    std::fs::write(&file, "DROP DATABASE nowhere;\n").unwrap();
    let run = || {
        let mut mysqld = Command::new(env!("CARGO_BIN_EXE_mysqld"));
        let out = mysqld
            .args(["--no-defaults", "--initialize-insecure"])
            .arg(format!("--datadir={}", data.display()))
            .arg(format!("--init-file={}", file.display()))
            .output()
            .unwrap();
        let log = String::from_utf8(out.stderr).unwrap();
        // The lines from the first error on, without time and thread.
        let errors = log.lines().skip_while(|l| !l.contains("[ERROR]"));
        let errors: Vec<String> = errors
            .map(|l| {
                l.splitn(3, ' ')
                    .nth(2)
                    .unwrap_or("")
                    .replace(data.to_str().unwrap(), "DIR")
            })
            .collect();
        (out.status.code(), errors)
    };
    let (code, errors) = run();
    assert_eq!(code, Some(1));
    assert_eq!(
        errors,
        [
            "[ERROR] [MY-000061] [Server] 1008  Can't drop database 'nowhere'; database doesn't exist.",
            "[ERROR] [MY-013455] [Server] The newly created data directory DIR/ by --initialize is unusable. You can remove it.",
            "[ERROR] [MY-010119] [Server] Aborting",
            "[System] [MY-015018] [Server] MySQL Server Initialization - end.",
        ]
    );
    let (code, errors) = run();
    assert_eq!(code, Some(1));
    assert_eq!(
        errors,
        [
            "[ERROR] [MY-010457] [Server] --initialize specified but the data directory has files in it. Aborting.",
            "[ERROR] [MY-013236] [Server] The designated data directory DIR/ is unusable. You can remove all files that the server added to it.",
            "[ERROR] [MY-010119] [Server] Aborting",
            "[System] [MY-015018] [Server] MySQL Server Initialization - end.",
        ]
    );
}
