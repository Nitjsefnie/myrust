//! Where going on would damage the data the process ends, and the next start finds what was on the disk before.
//!
//! `unsafe` here: a limit on the size of files stands for a full disk, and only a system call sets it.

#![allow(unsafe_code)]

mod common;

use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::{Command, Output};

use common::engine::*;
use innodb::btr0btr::btr_create;
use innodb::dict0mem::{DICT_CLUSTERED, DICT_UNIQUE};
use innodb::fil0types::FIL_PAGE_DATA;
use innodb::log0log::*;
use innodb::mtr0mtr::*;
use innodb::os0file::*;
use innodb::sync0rw::RW_X_LATCH;
use innodb::univ::*;

const SPACE: space_id_t = 7;
const ROOT: page_no_t = 3;
const AT: usize = FIL_PAGE_DATA + 900;

/// Adds one to a number in the free room of the only page of a tree.
fn count_up(mtr: &mut mtr_t) -> u32 {
    let b = mtr.page_get(page_id_t::new(SPACE, ROOT), RW_X_LATCH).unwrap();
    let n = innodb::mach0data::mach_read_from_4(mtr.page(b), AT) + 1;
    mtr.write_4(ptr_t::new(b, AT), n);
    n
}

/// The files of the directory that this process may not write
fn locked(dir: &TestDir) -> String {
    let refused = |name: &&str| {
        let e = os_file_create(&dir.path.join(name), false, OS_DATA_FILE, false).err()?;
        e.raw_os_error().filter(|&n| n == libc::EAGAIN)
    };
    let names = [
        "ibdata1",
        "undo_001",
        "#ib_16384_0.dblwr",
        "#innodb_redo/#ib_redo0",
        "t/a.ibd",
    ];
    names
        .into_iter()
        .filter(|n| refused(n).is_some())
        .collect::<Vec<_>>()
        .join(" ")
}

fn child(name: &str, dir: &TestDir) {
    if name == "locks" {
        return println!("locked: {}.", locked(dir));
    }
    if name == "make" {
        let srv = dir.start();
        create_space(SPACE, "./t/a.ibd");
        let root = btr_create(&mut mtr_t::start(), DICT_CLUSTERED | DICT_UNIQUE, SPACE, 11, true, None);
        assert_eq!(root, Ok(ROOT));
        return srv.shutdown().unwrap();
    }
    if name == "count" {
        let srv = dir.start();
        innodb::fil0fil::fil_ibd_open(SPACE, "t/a", "./t/a.ibd").unwrap();
        // By itself: an assertion that fails beside the open mini-transaction would end the process, too.
        let n = count_up(&mut mtr_t::start());
        println!("count: {n}.");
        return srv.shutdown().unwrap();
    }
    let _srv = dir.start();
    innodb::fil0fil::fil_ibd_open(SPACE, "t/a", "./t/a.ibd").unwrap();
    let n = count_up(&mut mtr_t::start());
    log_sys().flush_to_disk();
    std::fs::write(dir.path.join("sure"), n.to_string()).unwrap();
    if name == "panic" {
        let _ = std::panic::catch_unwind(|| {
            let mut mtr = mtr_t::start();
            count_up(&mut mtr);
            panic!("in the middle");
        });
    } else {
        // No file can grow any more: the disk is full.
        let none = libc::rlimit {
            rlim_cur: 4096,
            rlim_max: 4096,
        };
        // SAFETY: system calls with a valid argument.
        unsafe {
            libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
            libc::setrlimit(libc::RLIMIT_FSIZE, &raw const none);
        }
        count_up(&mut mtr_t::start());
        log_sys().flush_to_disk();
    }
    println!("still here");
}

fn run_child(name: &str, dir: &TestDir) -> Output {
    let mut c = Command::new(std::env::current_exe().unwrap());
    c.env("INNODB_TEST_CHILD", format!("{name} {}", dir.path.display()));
    c.args(["the_process_ends_before_damage", "--exact", "--nocapture"]);
    c.output().unwrap()
}

#[test]
fn the_process_ends_before_damage() {
    if let Ok(args) = std::env::var("INNODB_TEST_CHILD") {
        let (name, path) = args.split_once(' ').unwrap();
        return child(name, &TestDir::existing(PathBuf::from(path), 16384));
    }
    let mut dir = TestDir::new("abort", 16384);
    // An engine keeps its files, and their locks, until its process ends: each has one of its own.
    let run = |name: &str| {
        let done = run_child(name, &dir);
        let out = String::from_utf8_lossy(&done.stdout).into_owned();
        assert!(done.status.success(), "{name}: {out}");
        out
    };
    run("make");
    for name in ["panic", "full"] {
        let done = run_child(name, &dir);
        let err = String::from_utf8_lossy(&done.stderr);
        assert_eq!(done.status.signal(), Some(libc::SIGABRT), "{name}: {err}");
        let sure: u32 = std::fs::read_to_string(dir.path.join("sure")).unwrap().parse().unwrap();
        let out = run("count");
        assert!(out.contains(&format!("count: {}.", sure + 1)), "{name}: {out}");
    }
    let out = run("locks");
    assert!(out.contains("locked: ."), "{out}");

    // No other process may write the files of a running engine, also when more are open than it may have.
    dir.cfg.open_files = 10;
    let srv = dir.start();
    for n in 0..20 {
        create_space(SPACE + 1 + n, &format!("./t/b{n}.ibd"));
        log_sys().make_checkpoint_at_latest();
    }
    let out = String::from_utf8_lossy(&run_child("locks", &dir).stdout).into_owned();
    let all = "ibdata1 undo_001 #ib_16384_0.dblwr #innodb_redo/#ib_redo0";
    assert!(out.contains(&format!("locked: {all}.")), "{out}");
    srv.shutdown().unwrap();
}
