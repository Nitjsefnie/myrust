// Copyright (c) 2026, Oracle and/or its affiliates.

//! The packets of the server, held against those that MySQL 9.7.4 sends for the same commands.

use mysqld::auth::{Account, AclLookup};
use mysqld::{Server, ServerHooks, connection::kill_mysql, mysqld_main};
use protocol::{Dispatcher, Protocol, PsParam, SEND_EOF, SEND_NUM_ROWS, SendField};
use session::Thd;
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

/// Answers every statement with a row of the number 1.
struct SelectOne;
impl Dispatcher for SelectOne {
    fn query(&self, thd: &mut Thd, protocol: &mut Protocol, _: &[u8], _: &[PsParam<'_>]) -> bool {
        thd.reset_for_next_command();
        thd.da().reset_conditions();
        let column = SendField {
            db_name: b"",
            table_name: b"",
            org_table_name: b"",
            col_name: b"1",
            org_col_name: b"",
            length: 2,
            // NOT_NULL_FLAG, BINARY_FLAG
            flags: 129,
            decimals: 0,
            field_type: handler::FieldType::Longlong,
        };
        let columns = [(column, strings::my_charset_bin)].into_iter();
        let sent = protocol.send_result_metadata(thd, columns, SEND_NUM_ROWS | SEND_EOF);
        protocol.start_row();
        protocol.store_longlong(1, false, 0);
        if sent.is_ok() && protocol.end_row(thd).is_ok() {
            thd.my_eof();
        }
        false
    }
}

struct NoEngines;
impl ServerHooks for NoEngines {}

/// `root` without a password, `pw` with "Password1".
struct Two;
impl AclLookup for Two {
    fn find_acl_user(&self, user: &[u8], _: &[u8], _: &[u8]) -> Option<Account> {
        let auth_string = match user {
            b"root" => Vec::new(),
            b"pw" => stored_password(),
            _ => return None,
        };
        Some(Account {
            user: user.to_vec(),
            host: b"localhost".to_vec(),
            plugin: "caching_sha2_password".into(),
            auth_string,
            access: 0,
            dynamic: Vec::new(),
        })
    }
}

fn stored_password() -> Vec<u8> {
    // From CREATE USER on MySQL 9.7.4.
    let hex = "244124303041246703347C2778184D6B3647510B084F717D140E0B4A647455426B37346162432F37646231666B\
               6E6C6771756C4747497A665036566E7A41705633312E416E41";
    (0..hex.len() / 2)
        .map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap())
        .collect()
}

struct Client(UnixStream);

impl Client {
    fn read(&mut self) -> (u8, Vec<u8>) {
        let mut head = [0; 4];
        self.0.read_exact(&mut head).unwrap();
        let mut body = vec![0; u32::from_le_bytes([head[0], head[1], head[2], 0]) as usize];
        self.0.read_exact(&mut body).unwrap();
        (head[3], body)
    }

    fn write(&mut self, number: u8, body: &[u8]) {
        let mut packet = (body.len() as u32).to_le_bytes().to_vec();
        packet[3] = number;
        packet.extend_from_slice(body);
        self.0.write_all(&packet).unwrap();
    }

    /// The handshake; the answer of the server to it as (number, bytes).
    fn connect(socket: &str, user: &str, password: Option<&[u8]>, more: u32) -> (Client, (u8, Vec<u8>)) {
        let mut client = (0..100)
            .find_map(|_| {
                std::thread::sleep(Duration::from_millis(20));
                UnixStream::connect(socket).ok().map(Client)
            })
            .expect("the server listens");
        client.0.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let (_, greeting) = client.read();
        assert!(greeting.starts_with(b"\x0a9.7.4\0") && greeting.ends_with(b"\0caching_sha2_password\0"));
        let at = 1 + 6 + 4;
        let scramble = [&greeting[at..at + 8], &greeting[at + 8 + 19..at + 8 + 19 + 12]].concat();
        let hash = |parts: &[&[u8]]| -> [u8; 32] { Sha256::digest(parts.concat()).into() };
        let reply = password.map_or(Vec::new(), |p| {
            let stage1 = hash(&[p]);
            let mask = hash(&[&hash(&[&stage1]), &scramble]);
            stage1.iter().zip(mask).map(|(a, b)| a ^ b).collect()
        });
        // PROTOCOL_41, PLUGIN_AUTH, PLUGIN_AUTH_LENENC_CLIENT_DATA
        let capabilities: u32 = 512 | 1 << 19 | 1 << 21 | more;
        let mut packet = [capabilities.to_le_bytes(), (1u32 << 24).to_le_bytes()].concat();
        packet.push(255);
        packet.extend_from_slice(&[0; 23]);
        packet.extend_from_slice(user.as_bytes());
        packet.extend_from_slice(&[0, reply.len() as u8]);
        packet.extend_from_slice(&reply);
        packet.extend_from_slice(b"caching_sha2_password\0");
        client.write(1, &packet);
        let answer = client.read();
        (client, answer)
    }
}

const OK: &[u8] = b"\0\0\0\x02\0\0\0";

#[test]
fn packets_are_those_of_mysql() {
    let socket = std::env::temp_dir().join(format!("myrust-connect-{}.sock", std::process::id()));
    let socket = socket.to_str().unwrap().to_string();
    let option = format!("--socket={socket}");
    let data = std::env::temp_dir().join(format!("myrust-connect-{}", std::process::id()));
    std::fs::create_dir_all(&data).unwrap();
    let datadir = format!("--datadir={}", data.display());
    let server = std::thread::spawn(move || {
        let args: Vec<Vec<u8>> = ["/bin/mysqld", "--no-defaults", "--skip-networking", &option, &datadir]
            .map(|a| a.into())
            .to_vec();
        let brought = Server {
            dispatcher: Box::new(SelectOne),
            accounts: Box::new(Two),
            hooks: Box::new(NoEngines),
        };
        mysqld_main(&args, brought)
    });

    let (mut client, answer) = Client::connect(&socket, "root", None, 0);
    assert_eq!(answer, (2, OK.to_vec()));
    let mut ask = |command: &[u8], answers: &[&[u8]]| {
        client.write(0, command);
        for (i, wanted) in answers.iter().enumerate() {
            assert_eq!(client.read(), (i as u8 + 1, wanted.to_vec()), "{command:?} {i}");
        }
    };
    let column = b"\x03def\0\0\0\x011\0\x0c\x3f\0\x02\0\0\0\x08\x81\0\0\0\0";
    let eof = b"\xfe\0\0\x02\0";
    let unknown = b"\xff\x17\x04#08S01Unknown command";
    ask(b"\x0e", &[OK]);
    ask(b"\x03select 1", &[b"\x01", column, eof, b"\x011", eof]);
    ask(b"\x1b\x07\0", &[unknown]);
    // The warnings of a command that is no statement are those of the last one, and errors count.
    ask(b"\x1b\0\0", &[b"\xfe\x01\0\x02\0"]);
    ask(b"\x99", &[unknown]);
    ask(b"\x1c\0", &[b"\xff\x2b\x07#HY000Malformed communication packet."]);
    ask(b"\x0e", &[b"\0\0\0\x02\0\x03\0"]);

    // CLIENT_DEPRECATE_EOF: no EOF behind the columns, an OK packet with another first byte behind the rows.
    let (mut client, _) = Client::connect(&socket, "root", None, 1 << 24);
    client.write(0, b"\x03select 1");
    let answers: Vec<_> = (0..4).map(|_| client.read().1).collect();
    assert_eq!(answers[2..], [b"\x011".to_vec(), b"\xfe\0\0\x02\0\0\0".to_vec()]);

    // A password: the whole of it first, then from the cache.
    let (mut client, answer) = Client::connect(&socket, "pw", Some(b"Password1"), 0);
    assert_eq!(answer, (2, vec![1, 4]));
    client.write(3, b"Password1\0");
    assert_eq!(client.read(), (4, OK.to_vec()));
    let (mut client, answer) = Client::connect(&socket, "pw", Some(b"Password1"), 0);
    assert_eq!((answer, client.read()), ((2, vec![1, 3]), (3, OK.to_vec())));
    let (mut client, answer) = Client::connect(&socket, "pw", Some(b"other"), 0);
    assert_eq!(answer, (2, vec![1, 4]));
    client.write(3, b"other\0");
    let denied = b"\xff\x15\x04#28000Access denied for user 'pw'@'localhost' (using password: YES)";
    assert_eq!(client.read(), (4, denied.to_vec()));

    kill_mysql();
    assert_eq!(server.join().unwrap(), 0);
    assert!(!std::path::Path::new(&socket).exists());
}
