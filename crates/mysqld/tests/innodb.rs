// Copyright (c) 2026, the myrust contributors.

//! The server as a program, with InnoDB: the steps of innodb.tsv, privileges.tsv, components.tsv and binlog.tsv, taken by several sessions, have to end as on MySQL
//! 9.7.4 (tools/session_cases.py), and after a crash the tables have what the binary log has.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::Duration;

/// A connection, what of an answer has come already, and the status that the last EOF told
struct Client(UnixStream, Vec<u8>, u8);

impl Client {
    fn connect(socket: &Path, user: &str) -> Client {
        let mut client = (0..600)
            .find_map(|_| {
                std::thread::sleep(Duration::from_millis(50));
                UnixStream::connect(socket).ok().map(|s| Client(s, Vec::new(), 0))
            })
            .expect("the server listens");
        client.read();
        // LONG_PASSWORD, LONG_FLAG, LOCAL_FILES, PROTOCOL_41, TRANSACTIONS, SECURE_CONNECTION, PLUGIN_AUTH
        let flags: u32 = 1 | 4 | 0x80 | 0x200 | 0x2000 | 0x8000 | 0x80000;
        let mut hello = [flags.to_le_bytes(), (1u32 << 30).to_le_bytes()].concat();
        hello.push(255);
        hello.extend_from_slice(&[0; 23]);
        hello.extend_from_slice(format!("{user}\0\0caching_sha2_password\0").as_bytes());
        client.write(1, &hello);
        while !matches!(client.read().first(), Some(0 | 255) | None) {}
        client
    }

    /// COM_CHANGE_USER with an empty password, as tools/mysql_connection.py does it
    fn change_user(&mut self, user: &str, database: &str) {
        let names = format!("\x11{user}\0\0{database}\0");
        self.write(0, &[names.as_bytes(), &[255, 0], b"caching_sha2_password\0"].concat());
        assert_eq!(self.read()[0], 254);
        self.write(2, b"");
    }

    fn read(&mut self) -> Vec<u8> {
        let mut head = [0; 4];
        let ahead = std::mem::take(&mut self.1);
        head[..ahead.len()].copy_from_slice(&ahead);
        // Nothing: the connection has ended, or the answer does not come.
        if self.0.read_exact(&mut head[ahead.len()..]).is_err() {
            return Vec::new();
        }
        let mut body = vec![0; u32::from_le_bytes([head[0], head[1], head[2], 0]) as usize];
        self.0.read_exact(&mut body).unwrap();
        body
    }

    fn write(&mut self, number: u8, body: &[u8]) {
        let mut packet = (body.len() as u32).to_le_bytes().to_vec();
        packet[3] = number;
        packet.extend_from_slice(body);
        // Where the connection has ended, the answer tells it.
        let _ = self.0.write_all(&packet);
    }

    /// Whether nothing comes for a while
    fn waits(&mut self) -> bool {
        let mut first = [0];
        self.0.set_read_timeout(Some(Duration::from_millis(250))).unwrap();
        let read = self.0.read(&mut first);
        self.0.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        self.1.extend_from_slice(&first[..read.as_ref().map_or(0, |n| *n)]);
        read.is_err()
    }

    fn rows(&mut self) -> Vec<Vec<u8>> {
        let mut all = Vec::new();
        loop {
            let packet = self.read();
            if packet[0] == 254 && packet.len() < 9 {
                self.2 = packet[3];
                return all;
            }
            let failed = packet[0] == 255;
            all.push(packet);
            if failed {
                return all;
            }
        }
    }

    /// The answer as the file has it
    fn answer(&mut self) -> String {
        let first = self.read();
        if first.is_empty() {
            return "gone".into();
        }
        if first[0] == 251 {
            // LOAD DATA LOCAL INFILE: the file holds its own name; pieces of three bytes part its separators.
            let mut number = 1;
            for part in first[1..].chunks(3).chain([&b""[..]]) {
                number += 1;
                self.write(number, part);
            }
            return self.answer();
        }
        if first[0] == 255 {
            return error(&first);
        }
        if first[0] == 0 {
            let (changed, at) = length_encoded(&first, 1);
            let (insert_id, at) = length_encoded(&first, at);
            let warnings = u16::from_le_bytes([first[at + 2], first[at + 3]]);
            let text = text_values(&first[at + 4..])
                .first()
                .copied()
                .flatten()
                .unwrap_or_default();
            let (changed, insert_id) = (changed.unwrap(), insert_id.unwrap());
            return format!("OK {changed} {insert_id} {warnings} {}", escaped(Some(text)));
        }
        self.rows();
        let mut all = String::new();
        for row in self.rows() {
            if row[0] == 255 {
                return error(&row);
            }
            let values: Vec<String> = text_values(&row).into_iter().map(escaped).collect();
            all += &format!("({})", values.join(","));
        }
        if all.is_empty() { "no rows".into() } else { all }
    }

    /// COM_STMT_PREPARE, and COM_STMT_EXECUTE that asks for a cursor or has parameters, each a type and a value
    fn execute(&mut self, sql: &str, cursor: bool, params: &[Vec<u8>]) -> String {
        self.write(0, format!("\x16{sql}").as_bytes());
        let prepared = self.read();
        if prepared[0] == 255 {
            return error(&prepared);
        }
        // The columns, then the parameters, each with an EOF
        for at in [5, 7] {
            if prepared[at..at + 2] != [0, 0] {
                self.rows();
            }
        }
        let mut packet = [b"\x17", &prepared[1..5], &[cursor.into(), 1, 0, 0, 0]].concat();
        if !params.is_empty() {
            packet.extend([0].repeat(params.len().div_ceil(8)));
            packet.push(1);
            packet.extend(params.iter().flat_map(|p| [p[0], 0]));
            packet.extend(params.iter().flat_map(|p| &p[1..]));
        }
        self.write(0, &packet);
        let first = self.read();
        if matches!(first[0], 0 | 255) {
            return if first[0] == 0 { "OK".into() } else { error(&first) };
        }
        if let Some(failed) = self.rows().last().filter(|p| p[0] == 255) {
            return error(failed);
        }
        if self.2 & 64 != 0 {
            "cursor".into()
        } else {
            self.binary_rows()
        }
    }

    /// The rows in hexadecimal digits, and whether a cursor has no more of them
    fn binary_rows(&mut self) -> String {
        let mut all = String::new();
        for row in self.rows() {
            if row[0] == 255 {
                return error(&row);
            }
            all += &row.iter().map(|b| format!("{b:02x}")).collect::<String>();
            all.push(' ');
        }
        all + if self.2 & 128 != 0 { "end" } else { "more" }
    }

    fn run(&mut self, sql: &str) -> String {
        self.write(0, format!("\x03{sql}").as_bytes());
        self.answer()
    }
}

/// A length and where it ends; `None` is NULL.
fn length_encoded(packet: &[u8], at: usize) -> (Option<usize>, usize) {
    let size = match packet[at] {
        251 => return (None, at + 1),
        252 => 2,
        253 => 3,
        254 => 8,
        first => return (Some(first.into()), at + 1),
    };
    let bytes = &packet[at + 1..at + 1 + size];
    let length = bytes.iter().rev().fold(0, |n, &b| n << 8 | usize::from(b));
    (Some(length), at + 1 + size)
}

fn text_values(packet: &[u8]) -> Vec<Option<&[u8]>> {
    let (mut at, mut values) = (0, Vec::new());
    while at < packet.len() {
        let (size, start) = length_encoded(packet, at);
        at = start + size.unwrap_or(0);
        values.push(size.map(|size| &packet[start..start + size]));
    }
    values
}

fn escaped(value: Option<&[u8]>) -> String {
    let Some(value) = value else { return "NULL".into() };
    let text = String::from_utf8_lossy(value);
    let text = text.replace('\\', "\\\\").replace('\t', "\\t").replace('\n', "\\n");
    format!("'{text}'")
}

fn error(packet: &[u8]) -> String {
    let code = u16::from_le_bytes([packet[1], packet[2]]);
    format!("{code} {}", escaped(Some(&packet[9..])))
}

/// The answer without the numbers that no two servers have the same: of transactions, tables and the server itself
fn plain(text: &str, uuid: &str) -> String {
    let text = text.replace(uuid, "UUID");
    let mut text = text.as_str();
    let mut out = String::new();
    while let Some(at) = ["xid=", "table_id: "]
        .iter()
        .filter_map(|word| Some(text.find(word)? + word.len()))
        .min()
    {
        out += &text[..at];
        text = text[at..].trim_start_matches(|c: char| c.is_ascii_digit());
    }
    out + text
}

/// The server on a data directory of its own, which goes with it
struct Server {
    base: PathBuf,
    options: Vec<String>,
    child: Option<Child>,
}

impl Server {
    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_mysqld"));
        command.args(["--defaults-file=/dev/null", "--user=root", "--skip-networking"]);
        command.arg(format!("--datadir={}/data", self.base.display()));
        command.arg(format!("--socket={}/s", self.base.display()));
        command.arg(format!("--log-error={}/log", self.base.display()));
        command.arg(format!("--secure-file-priv={}", self.base.display()));
        command.args(&self.options);
        command
    }

    fn start(name: &str) -> Server {
        Server::start_with(name, &[])
    }

    fn start_with(name: &str, options: &[&str]) -> Server {
        let base = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir(&base).unwrap();
        let mut server = Server {
            base,
            options: options.iter().map(|o| o.to_string()).collect(),
            child: None,
        };
        assert!(
            server
                .command()
                .arg("--initialize-insecure")
                .status()
                .unwrap()
                .success()
        );
        server.child = Some(server.command().spawn().unwrap());
        server
    }

    /// Ends it in order.
    fn stop(&mut self) -> bool {
        let Some(mut child) = self.child.take() else {
            return true;
        };
        Client::connect(&self.base.join("s"), "root").run("SHUTDOWN");
        child.wait().unwrap().success()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop();
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

/// The sessions of a case by their numbers, with those of their connections
struct Sessions<'a> {
    socket: &'a Path,
    open: HashMap<u8, (Client, String)>,
}

impl Sessions<'_> {
    fn get(&mut self, name: u8) -> &mut (Client, String) {
        self.open.entry(name).or_insert_with(|| {
            let mut client = Client::connect(self.socket, "root");
            let id = client.run("SELECT CONNECTION_ID()");
            client.run("USE innodb_s");
            client.run("SET SESSION default_storage_engine = InnoDB");
            client.0.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
            (client, id.trim_matches(['(', ')', '\'']).into())
        })
    }

    fn step(&mut self, line: &str, expected: &str) -> String {
        let (name, kind) = (line.as_bytes()[0], line.as_bytes()[1]);
        let mut sql = line[2..].trim().to_string();
        if kind == b'@' {
            let client = Client::connect(self.socket, &sql);
            client.0.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
            self.open.insert(name, (client, String::new()));
            return "connected".into();
        }
        let named = |sql: &str| {
            sql.as_bytes()
                .windows(2)
                .position(|w| w[0] == b'$' && w[1].is_ascii_digit())
        };
        while let Some(at) = named(&sql) {
            let id = self.get(sql.as_bytes()[at + 1]).1.clone();
            sql.replace_range(at..at + 2, &id);
        }
        let client = &mut self.get(name).0;
        if matches!(kind, b':' | b'>') {
            client.write(0, format!("\x03{sql}").as_bytes());
        }
        if kind == b'=' {
            let (user, database) = sql.split_once(' ').unwrap_or((&sql, ""));
            client.change_user(user, database);
        }
        // `1 2`: the number of the statement, which a session counts from 1, and how many rows to fetch
        let mut numbers = sql.split(' ').map(|n| n.parse().unwrap_or(0u32).to_le_bytes());
        let mut command = |com: u8, count| {
            let numbers: Vec<[u8; 4]> = numbers.by_ref().take(count).collect();
            client.write(0, &[&[com], numbers.concat().as_slice()].concat());
        };
        match kind {
            b'%' => return client.execute(&sql, true, &[]),
            b'#' => {
                let (params, sql) = sql.split_once(' ').expect("parameters and a statement");
                let byte = |digits: &[u8]| u8::from_str_radix(std::str::from_utf8(digits).unwrap(), 16).unwrap();
                let params: Vec<Vec<u8>> = params
                    .split(',')
                    .map(|p| p.as_bytes().chunks(2).map(byte).collect())
                    .collect();
                return client.execute(sql, false, &params);
            }
            b'+' => {
                command(28, 2);
                return client.binary_rows();
            }
            b'-' => command(26, 1),
            b'!' => {
                command(25, 1);
                return "closed".into();
            }
            _ => {}
        }
        if matches!(kind, b'>' | b'?') && expected == "waits" && client.waits() {
            return expected.into();
        }
        client.answer()
    }
}

fn end_as_on_mysql(server: &mut Server, cases: &str) {
    let socket = server.base.join("s");
    let mut client = Client::connect(&socket, "root");
    client.run("CREATE DATABASE innodb_s");
    let uuid = client.run("SELECT @@server_uuid");
    let uuid = uuid.trim_matches(['(', ')', '\'']);
    let new = || Sessions {
        socket: &socket,
        open: HashMap::new(),
    };
    let (mut sessions, mut case, mut wrong) = (new(), "", Vec::new());
    for line in cases.lines() {
        let Some((step, expected)) = line.split_once('\t') else {
            (sessions, case) = (new(), line);
            continue;
        };
        let ours = plain(&sessions.step(step, expected), uuid);
        if ours != expected {
            let same = ours.bytes().zip(expected.bytes()).take_while(|(a, b)| a == b).count();
            let from = |text: &str| {
                text.chars()
                    .skip(same.saturating_sub(150))
                    .take(300)
                    .collect::<String>()
            };
            let (ours, expected) = (from(&ours), from(expected));
            wrong.push(format!("{case}: {step}\n  ours:  {ours}\n  MySQL: {expected}"));
        }
    }
    drop(sessions);
    // Its text says how much of the stack was used.
    let mut client = Client::connect(&socket, "root");
    client.run("SET @s = CONCAT('SELECT 1', REPEAT('+1', 50000))");
    assert!(
        client.run("PREPARE s FROM @s").starts_with("1436 "),
        "a stack that is too small"
    );
    assert_eq!(client.run("SELECT 1"), "('1')");
    assert!(
        wrong.is_empty(),
        "{} differ:\n{}",
        wrong.len(),
        wrong[..wrong.len().min(20)].join("\n")
    );
    assert!(server.stop(), "the server ends well");
}

#[test]
fn sessions_end_as_on_mysql() {
    let cases = concat!(include_str!("innodb.tsv"), include_str!("privileges.tsv"));
    end_as_on_mysql(&mut Server::start("innodb"), cases);
}

#[test]
fn log_is_as_mysqls() {
    end_as_on_mysql(&mut Server::start("binlog"), include_str!("binlog.tsv"));
}

/// INSTALL and UNINSTALL, and what validate_password and connection_control do meanwhile
#[test]
fn components_come_and_go_as_in_mysql() {
    end_as_on_mysql(&mut Server::start("components"), include_str!("components.tsv"));
}

/// What the options name stays out of the log. A comma belongs to the name.
#[test]
fn databases_stay_out_of_the_log() {
    let server = Server::start_with("filter", &["--binlog-ignore-db=other", "--binlog-ignore-db=a,b"]);
    let mut client = Client::connect(&server.base.join("s"), "root");
    for db in ["other", "a,b", "a"] {
        client.run(&format!("CREATE DATABASE `{db}`"));
        client.run(&format!("USE `{db}`"));
        client.run("CREATE TABLE t (i INT)");
        assert_eq!(client.run("INSERT INTO t VALUES (1)"), "OK 1 0 0 ''");
    }
    let status = client.run("SHOW BINARY LOG STATUS");
    assert!(status.contains("'','other,a,b'"), "{status}");
    let last_events = |client: &mut Client| {
        let logs = client.run("SHOW BINARY LOGS");
        let last = logs.rsplit("('").next().unwrap().split('\'').next().unwrap();
        client.run(&format!("SHOW BINLOG EVENTS IN '{last}'"))
    };
    let events = last_events(&mut client);
    assert!(!events.contains("other") && !events.contains("a,b"), "{events}");
    assert!(
        events.contains("use `a`; CREATE TABLE t") && events.contains("(a.t)"),
        "{events}"
    );
    // One statement changes tables of both kinds: only what is logged is named.
    client.run("CREATE TRIGGER tr AFTER INSERT ON t FOR EACH ROW INSERT INTO other.t VALUES (NEW.i)");
    client.run("FLUSH BINARY LOGS");
    assert_eq!(client.run("INSERT INTO t VALUES (2)"), "OK 1 0 0 ''");
    let update = "UPDATE t JOIN other.t o ON o.i < 2 SET t.i = 7, o.i = 8";
    assert!(client.run(update).starts_with("OK 3 "));
    let events = last_events(&mut client);
    assert!(
        !events.contains("other") && events.matches("(a.t)").count() == 2,
        "{events}"
    );
}

/// Three sessions insert until the server is killed, while the log is changed for a new one: then the table has the rows
/// that the logs have, and no others, and no GTID is missing. A temporary table does not keep the server from starting.
#[test]
fn rows_and_log_agree_after_a_kill() {
    let mut server = Server::start("crash");
    let socket = server.base.join("s");
    let create = "CREATE TABLE mysql.t (id INT AUTO_INCREMENT PRIMARY KEY, a INT)";
    assert!(Client::connect(&socket, "root").run(create).starts_with("OK"));
    for round in 0..3 {
        let inserts = |_| {
            let mut client = Client::connect(&socket, "root");
            std::thread::spawn(move || while client.run("INSERT INTO mysql.t (a) VALUES (1), (2)").starts_with("OK") {})
        };
        let mut sessions: Vec<_> = (0..3).map(inserts).collect();
        // Each of these changes the dictionary.
        let mut client = Client::connect(&socket, "root");
        sessions.push(std::thread::spawn(move || {
            let all_done = |i| {
                let statements = [
                    format!("CREATE TABLE mysql.d{round}_{i} (a INT)"),
                    format!("CREATE PROCEDURE mysql.p{round}_{i}() SELECT 1"),
                    format!("DROP PROCEDURE mysql.p{round}_{i}"),
                    format!("CREATE TABLE mysql.f{round}_{i} (a TEXT, FULLTEXT (a))"),
                    format!("ALTER TABLE mysql.f{round}_{i} ADD FULLTEXT b (a)"),
                    format!("DROP TABLE mysql.f{round}_{i}"),
                ];
                statements.iter().all(|sql| client.run(sql).starts_with("OK"))
            };
            (0..).all(all_done);
        }));
        let mut own = Client::connect(&socket, "root");
        for _ in 0..6 {
            std::thread::sleep(Duration::from_millis(100));
            assert_eq!(own.run("FLUSH BINARY LOGS"), "OK 0 0 0 ''");
        }
        assert_eq!(own.run("CREATE TEMPORARY TABLE mysql.q (a INT)"), "OK 0 0 0 ''");
        assert_eq!(own.run("INSERT INTO mysql.q VALUES (1)"), "OK 1 0 0 ''");
        std::thread::sleep(Duration::from_millis(100));
        let mut child = server.child.take().unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        // A session whose answer breaks off in the midst ends with a panic.
        sessions.into_iter().for_each(|s| drop(s.join()));
        let _ = std::fs::remove_file(&socket);
        server.child = Some(server.command().spawn().unwrap());
        let mut client = Client::connect(&socket, "root");
        let logs = client.run("SHOW BINARY LOGS");
        let events: String = (logs.split("('").skip(1))
            .map(|log| client.run(&format!("SHOW BINLOG EVENTS IN '{}'", log.split('\'').next().unwrap())))
            .collect();
        let logged = 2 * events.matches("'Write_rows'").count();
        assert!(logged > 0);
        assert_eq!(client.run("SELECT COUNT(*) FROM mysql.t"), format!("('{logged}')"));
        let count = |text: &str| events.matches(text).count();
        let made = count("CREATE TABLE mysql.d");
        let tables = "SELECT COUNT(*) FROM information_schema.tables WHERE table_name LIKE 'd_\\_%'";
        assert_eq!(client.run(tables), format!("('{made}')"));
        let kept = count(" PROCEDURE `mysql`.`p") - count("DROP PROCEDURE mysql.p");
        let routines = "SELECT COUNT(*) FROM information_schema.routines WHERE routine_schema = 'mysql'";
        assert_eq!(client.run(routines), format!("('{kept}')"));
        // Five auxiliary tables of each table, and six of each of its FULLTEXT indexes
        let dropped = count("DROP TABLE `mysql`.`f");
        let (kept, altered) = (
            count("CREATE TABLE mysql.f") - dropped,
            count("ALTER TABLE mysql.f") - dropped,
        );
        let auxiliary = "SELECT COUNT(*) FROM information_schema.innodb_tables WHERE name LIKE 'mysql/fts\\_%'";
        assert_eq!(client.run(auxiliary), format!("('{}')", 11 * kept + 6 * altered));
        let executed = client.run("SELECT @@GLOBAL.gtid_executed");
        assert!(
            executed.contains(":1-") && executed.matches(':').count() == 1,
            "{executed}"
        );
        assert_eq!(client.run("SELECT @@GLOBAL.gtid_purged"), "('')");
    }
}

/// Shared tablespaces, one of them in another directory that the options name, and their rows are there after a kill. A dropped one
/// is gone with its file.
#[test]
fn tablespaces_outlast_a_kill() {
    let other = Path::new(env!("CARGO_TARGET_TMPDIR")).join("tablespaces");
    let _ = std::fs::remove_dir_all(&other);
    std::fs::create_dir(&other).unwrap();
    let option = format!("--innodb-directories={}", other.display());
    let mut server = Server::start_with("spaces", &[&option]);
    let socket = server.base.join("s");
    let mut client = Client::connect(&socket, "root");
    for sql in [
        "CREATE TABLESPACE a ADD DATAFILE 'a.ibd'".into(),
        format!("CREATE TABLESPACE b ADD DATAFILE '{}/b.ibd'", other.display()),
        "CREATE TABLESPACE c ADD DATAFILE 'c.ibd'".into(),
        "CREATE TABLE mysql.a (i INT PRIMARY KEY) TABLESPACE=a".into(),
        "CREATE TABLE mysql.b (i INT PRIMARY KEY) TABLESPACE=b".into(),
        "INSERT INTO mysql.a VALUES (1), (2)".into(),
        "INSERT INTO mysql.b VALUES (3)".into(),
        "ALTER TABLESPACE a RENAME TO d".into(),
        "DROP TABLESPACE c".into(),
    ] {
        assert!(client.run(&sql).starts_with("OK"), "{sql}");
    }
    assert!(!server.base.join("data/c.ibd").exists());
    let mut child = server.child.take().unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    let _ = std::fs::remove_file(&socket);
    server.child = Some(server.command().spawn().unwrap());
    let mut client = Client::connect(&socket, "root");
    assert_eq!(
        client.run("SELECT i FROM mysql.b UNION ALL SELECT i FROM mysql.a"),
        "('3')('1')('2')"
    );
    assert!(client.run("SHOW CREATE TABLE mysql.a").contains("TABLESPACE `d`"));
    assert!(
        client
            .run("CREATE TABLE mysql.c (i INT) TABLESPACE=b")
            .starts_with("OK")
    );
    for sql in [
        "DROP TABLE mysql.a, mysql.b, mysql.c",
        "DROP TABLESPACE b",
        "DROP TABLESPACE d",
    ] {
        assert!(client.run(sql).starts_with("OK"), "{sql}");
    }
    assert!(!other.join("b.ibd").exists() && !server.base.join("data/a.ibd").exists());
    drop(server);
    std::fs::remove_dir(&other).unwrap();
}

/// The binary log brings a commit back after a kill, but not what it did to the documents of a FULLTEXT index.
#[test]
fn deleted_documents_outlast_a_kill() {
    let mut server = Server::start("documents");
    let socket = server.base.join("s");
    let mut client = Client::connect(&socket, "root");
    for sql in [
        "CREATE TABLE mysql.a (FTS_DOC_ID BIGINT UNSIGNED NOT NULL PRIMARY KEY, b TEXT, FULLTEXT (b))",
        "INSERT INTO mysql.a VALUES (1, 'one word'), (2, 'other word')",
        "SET GLOBAL innodb_optimize_fulltext_only = 1",
    ] {
        assert!(client.run(sql).starts_with("OK"), "{sql}");
    }
    // The documents go to the auxiliary tables.
    client.run("OPTIMIZE TABLE mysql.a");
    client.run("DELETE FROM mysql.a WHERE FTS_DOC_ID = 1");
    let mut child = server.child.take().unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    let _ = std::fs::remove_file(&socket);
    server.child = Some(server.command().spawn().unwrap());
    let mut client = Client::connect(&socket, "root");
    let sql = "SELECT COUNT(*) FROM mysql.a WHERE MATCH (b) AGAINST ('word')";
    assert_eq!(client.run(sql), "('1')");
}

/// Two servers on one directory would write over each other. The second one changes nothing and waits.
#[test]
fn a_second_server_waits_for_the_first() {
    let mut server = Server::start("second");
    let mut client = Client::connect(&server.base.join("s"), "root");
    assert!(client.run("CREATE TABLE mysql.t (a INT PRIMARY KEY)").starts_with("OK"));
    let (socket, log) = (server.base.join("s2"), server.base.join("log2.err"));
    let mut second = server.command();
    second.arg(format!("--socket={}", socket.display()));
    second.arg(format!("--log-error={}", log.display()));
    let mut second = second.spawn().unwrap();
    let refused = (0..600).any(|_| {
        std::thread::sleep(Duration::from_millis(50));
        std::fs::read_to_string(&log)
            .is_ok_and(|t| t.contains("[MY-012574] [InnoDB] Unable to lock ./ibdata1 error: 11"))
    });
    let inserted = client.run("INSERT INTO mysql.t VALUES (1)");
    let logs = client.run("SHOW BINARY LOGS");
    let log_name = logs.rsplit("('").next().unwrap().split('\'').next().unwrap();
    let show = format!("SHOW BINLOG EVENTS IN '{log_name}'");
    let events = client.run(&show);
    drop(client);
    let stopped = server.stop();
    if !refused || !stopped {
        second.kill().unwrap();
    }
    assert!(refused && stopped);
    server.child = Some(second);
    let mut client = Client::connect(&socket, "root");
    assert_eq!(inserted, "OK 1 0 0 ''");
    assert_eq!(client.run("SELECT COUNT(*) FROM mysql.t"), "('1')");
    let all = client.run(&show);
    assert!(
        events.contains("'Write_rows'") && all.starts_with(&events),
        "{events}\n{all}"
    );
    client.run("SHUTDOWN");
    assert!(server.child.take().unwrap().wait().unwrap().success());
}

/// A server takes the changes of another one, goes on after it was killed, and takes what BINLOG brings of the log's file.
#[test]
fn a_replica_has_what_its_source_has() {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .unwrap()
        .port();
    let port = format!("--port={port}");
    let source_options = [
        "--skip-networking=0",
        "--bind-address=127.0.0.1",
        "--mysqlx=0",
        &port,
        "--server-id=1",
    ];
    let (source, mut replica) = std::thread::scope(|s| {
        let source = s.spawn(|| Server::start_with("source", &source_options));
        let replica = Server::start_with("replica", &["--server-id=2"]);
        (source.join().unwrap(), replica)
    });
    let mut ours = Client::connect(&source.base.join("s"), "root");
    let connect = |replica: &Server| Client::connect(&replica.base.join("s"), "root");
    let mut theirs = connect(&replica);
    let run = |client: &mut Client, sql: &str| {
        let answer = client.run(sql);
        assert!(answer.starts_with("OK"), "{sql}: {answer}");
    };
    let values = |answer: String| answer.trim_matches(['(', ')', '\'']).replace("'", "");
    let log = values(ours.run("SHOW BINARY LOGS"))
        .split(',')
        .next()
        .unwrap()
        .to_string();
    run(&mut ours, "CREATE USER repl@'%' IDENTIFIED BY 'of the source'");
    run(&mut ours, "GRANT REPLICATION SLAVE ON *.* TO repl@'%'");
    let port = &port["--port=".len()..];
    // The password goes over in clear, which takes TLS, and nothing but the default asks for that.
    let change = format!(
        "CHANGE REPLICATION SOURCE TO SOURCE_HOST='127.0.0.1', SOURCE_PORT={port}, SOURCE_USER='repl', SOURCE_PASSWORD='of the source', \
         SOURCE_LOG_FILE='{log}', SOURCE_LOG_POS=4, SOURCE_SSL_CA='{}'",
        source.base.join("data/ca.pem").display()
    );
    run(&mut theirs, &change);
    run(&mut theirs, "SET GLOBAL super_read_only = ON");
    run(&mut theirs, "START REPLICA");
    let agree = |ours: &mut Client, theirs: &mut Client, tables: &[&str]| {
        let status = values(ours.run("SHOW BINARY LOG STATUS"));
        let mut status = status.split(',');
        let wait = format!(
            "SELECT SOURCE_POS_WAIT('{}', {}, 30)",
            status.next().unwrap(),
            status.next().unwrap()
        );
        let waited = theirs.run(&wait);
        let state = "SELECT LAST_ERROR_MESSAGE FROM performance_schema.replication_applier_status_by_worker";
        assert!(
            !["(NULL)", "('-1')"].contains(&waited.as_str()),
            "{waited} {}",
            theirs.run(state)
        );
        for table in tables {
            let select = format!("SELECT * FROM r.{table} ORDER BY 1, 2");
            let (a, b) = (ours.run(&select), theirs.run(&select));
            assert!(a.starts_with("('") && a == b, "{table}:\n{a}\n{b}");
        }
    };
    for sql in [
        "CREATE DATABASE r",
        "CREATE TABLE r.t (id INT AUTO_INCREMENT PRIMARY KEY, a VARCHAR(20), j JSON, d DECIMAL(9,3), n INT INVISIBLE)",
        "INSERT INTO r.t (a, j, d) VALUES ('one', '{\"a\": [1, null]}', -1.5), ('two', NULL, 7), (NULL, '3', NULL)",
        "UPDATE r.t SET j = JSON_SET(j, '$.b', 2), a = CONCAT(a, '!') WHERE id = 1",
        "DELETE FROM r.t WHERE id = 2",
        "CREATE TABLE r.without_key (a INT, b INT)",
        "INSERT INTO r.without_key VALUES (1, 1), (1, 1), (2, 2)",
        "DELETE FROM r.without_key WHERE a = 1 LIMIT 1",
        "CREATE TABLE r.copy SELECT * FROM r.t",
        "BEGIN",
        "INSERT INTO r.copy (id, a) VALUES (10, 'stays')",
        "SAVEPOINT s",
        "INSERT INTO r.copy (id, a) VALUES (11, 'goes')",
        "ROLLBACK TO s",
        "COMMIT",
        "SET SESSION binlog_format = STATEMENT",
        "SET @u = 'variable'",
        "INSERT INTO r.copy (id, a) VALUES (12, @u)",
        "SET SESSION binlog_format = ROW",
        "CREATE EVENT r.e ON SCHEDULE EVERY 1 SECOND DO INSERT INTO r.without_key VALUES (7, 7)",
        "ALTER EVENT r.e COMMENT 'still of the source'",
    ] {
        run(&mut ours, sql);
    }
    let all = ["t", "without_key", "copy"];
    // The event may write into the third one between a look at the log and one at the rows.
    agree(&mut ours, &mut theirs, &["t", "copy"]);
    // An event runs at the source only.
    let event = "SELECT status, event_comment FROM information_schema.events WHERE event_schema = 'r'";
    assert_eq!(theirs.run(event), "('REPLICA_SIDE_DISABLED','still of the source')");
    run(&mut ours, "DROP EVENT r.e");
    // The replica is killed, and the source goes on without it.
    let mut child = replica.child.take().unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    let _ = std::fs::remove_file(replica.base.join("s"));
    run(&mut ours, "INSERT INTO r.t (a) VALUES ('in between')");
    replica.child = Some(replica.command().spawn().unwrap());
    let mut theirs = connect(&replica);
    run(&mut ours, "INSERT INTO r.t (a) VALUES ('later')");
    agree(&mut ours, &mut theirs, &all);
    // The source knows the password now, and a proof of it is enough without TLS.
    run(&mut theirs, "STOP REPLICA");
    run(&mut theirs, "CHANGE REPLICATION SOURCE TO SOURCE_SSL = 0");
    run(&mut theirs, "START REPLICA");
    run(&mut ours, "INSERT INTO r.t (a) VALUES ('in clear')");
    agree(&mut ours, &mut theirs, &all);
    run(&mut theirs, "STOP REPLICA");
    run(&mut theirs, "SET GLOBAL super_read_only = OFF");
    // The rows of one more statement, as mysqlbinlog writes them
    run(&mut ours, "FLUSH BINARY LOGS");
    run(&mut ours, "INSERT INTO r.t (a) VALUES ('by hand')");
    run(&mut ours, "UPDATE r.without_key SET b = 5");
    let log = values(ours.run("SHOW BINARY LOG STATUS"));
    let log = std::fs::read(source.base.join("data").join(log.split(',').next().unwrap())).unwrap();
    let (mut at, mut events) = (4, Vec::new());
    while at < log.len() {
        let length = u32::from_le_bytes(log[at + 9..at + 13].try_into().unwrap()) as usize;
        // FORMAT_DESCRIPTION, TABLE_MAP, WRITE_ROWS, UPDATE_ROWS
        if [15, 19, 30, 31].contains(&log[at + 4]) {
            events.extend_from_slice(&log[at..at + length]);
        }
        at += length;
    }
    let mut text = Vec::new();
    mysys::base64::base64_encode(&events, &mut text);
    run(&mut theirs, &format!("BINLOG '{}'", String::from_utf8(text).unwrap()));
    for table in all {
        let select = format!("SELECT * FROM r.{table} ORDER BY 1, 2");
        assert_eq!(ours.run(&select), theirs.run(&select));
    }
}

/// The files of a directory tree with what they hold, without those that a server writes in read-only mode too
fn files(dir: &Path, all: &mut Vec<(PathBuf, Vec<u8>)>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap();
        if path.is_dir() {
            if name != "#innodb_temp" {
                files(&path, all);
            }
        } else if name.ends_with(".ibd")
            || name.starts_with("ibdata")
            || name.starts_with("undo_")
            || name.starts_with("#ib_")
        {
            all.push((path.clone(), std::fs::read(&path).unwrap()));
        }
    }
    all.sort();
}

/// Read-only mode changes no file of InnoDB. After a clean end a damaged page is reported, not replaced by an older copy of it, and
/// with innodb_force_recovery the other rows are there.
#[test]
fn files_stay_as_they_are_read_only_or_damaged() {
    let mut server = Server::start("modes");
    let socket = server.base.join("s");
    let restart = |server: &mut Server, option: &str| {
        assert!(server.stop());
        let _ = std::fs::remove_file(&socket);
        server.options = vec![option.into()];
        server.child = Some(server.command().spawn().unwrap());
        Client::connect(&socket, "root")
    };
    let mut client = Client::connect(&socket, "root");
    for sql in [
        "CREATE TABLE mysql.t (i INT PRIMARY KEY, c CHAR(200))",
        "CREATE TABLE mysql.u LIKE mysql.t",
        "INSERT INTO mysql.t WITH RECURSIVE n AS (SELECT 1 i UNION ALL SELECT i + 1 FROM n WHERE i < 200) SELECT i, 'a' FROM n",
        "INSERT INTO mysql.u VALUES (1, 'a'), (2, 'b')",
        "UPDATE mysql.t SET c = 'c'",
    ] {
        assert!(client.run(sql).starts_with("OK"), "{sql}");
    }
    drop(client);
    let mut client = restart(&mut server, "--innodb-read-only");
    let data = server.base.join("data");
    let (mut before, mut after) = (Vec::new(), Vec::new());
    files(&data, &mut before);
    assert_eq!(client.run("SELECT c, COUNT(*) FROM mysql.t GROUP BY c"), "('c','200')");
    for sql in ["INSERT INTO mysql.t VALUES (3, 'd')", "DELETE FROM mysql.t"] {
        let refused = "1015 'Can't lock file (errno: 165 - Table is read only)'";
        assert_eq!(client.run(sql), refused);
    }
    for sql in ["CREATE TABLE mysql.v (i INT)", "ALTER TABLE mysql.t ADD d INT"] {
        assert_eq!(client.run(sql), "1836 'Running in read-only mode'", "{sql}");
    }
    assert!(client.run("DROP TABLE mysql.t").starts_with("3604 "));
    drop(client);
    let client = restart(&mut server, "--innodb-read-only");
    files(&data, &mut after);
    assert!(!before.is_empty() && before == after);
    drop(client);

    // Row 10 leads out of the records of its page.
    assert!(server.stop());
    let path = data.join("mysql/t.ibd");
    let mut bytes = std::fs::read(&path).unwrap();
    let key = 10 | 1u32 << 31;
    let row = bytes.windows(4).position(|w| w == key.to_be_bytes()).unwrap();
    let beyond = (16384 - row % 16384 + 5) as u16;
    bytes[row - 2..row].copy_from_slice(&beyond.to_be_bytes());
    std::fs::write(&path, &bytes).unwrap();
    let mut client = restart(&mut server, "--innodb-fast-shutdown=1");
    let damaged = "1034 'Incorrect key file for table 't'; try to repair it'";
    assert_eq!(client.run("SELECT COUNT(c) FROM mysql.t"), damaged);
    assert_eq!(client.run("SELECT i FROM mysql.u"), "('1')('2')");
    drop(client);
    let mut client = restart(&mut server, "--innodb-force-recovery=1");
    // The rest of that page is left out.
    let left = "SELECT MIN(i), MAX(i), COUNT(c), SUM(i BETWEEN 9 AND 11) FROM mysql.t";
    assert_eq!(client.run(left), "('1','200','176','1')");
    assert_eq!(client.run("SELECT i FROM mysql.u"), "('1')('2')");
    assert_eq!(client.run("DROP TABLE mysql.t"), "OK 0 0 0 ''");
}

/// The old table keeps its name and its rows if the new one of an ALTER by copy does not get its own.
#[test]
fn a_copy_without_its_name_leaves_the_table() {
    let server = Server::start("copy");
    let mut client = Client::connect(&server.base.join("s"), "root");
    for sql in [
        "CREATE TABLE mysql.t (i INT PRIMARY KEY)",
        "INSERT INTO mysql.t VALUES (1), (2)",
    ] {
        assert!(client.run(sql).starts_with("OK"), "{sql}");
    }
    let file = server.base.join("data/mysql/u.ibd");
    std::fs::write(&file, "").unwrap();
    let refused = client.run("ALTER TABLE mysql.t ADD c INT, RENAME TO mysql.u, ALGORITHM = COPY");
    assert!(
        refused.starts_with("1025 ") && refused.contains("to './mysql/u' (errno: 184 - Tablespace already exists)"),
        "{refused}"
    );
    assert_eq!(client.run("SELECT * FROM mysql.t"), "('1')('2')");
    std::fs::remove_file(&file).unwrap();
    let alter = "ALTER TABLE mysql.t ADD c INT, RENAME TO mysql.u, ALGORITHM = COPY";
    assert!(client.run(alter).starts_with("OK 2 "));
    assert_eq!(client.run("SELECT * FROM mysql.u"), "('1',NULL)('2',NULL)");
}
