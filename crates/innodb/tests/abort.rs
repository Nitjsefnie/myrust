//! Where going on would damage the data the process ends, and the next start finds what was on the disk before.
//!
//! `unsafe` here: a limit on the size of files stands for a full disk, and only a system call sets it.

#![allow(unsafe_code)]

mod common;

use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::Command;

use common::engine::*;
use innodb::btr0btr::btr_create;
use innodb::dict0mem::{DICT_CLUSTERED, DICT_UNIQUE};
use innodb::fil0types::FIL_PAGE_DATA;
use innodb::log0log::*;
use innodb::mtr0mtr::*;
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

fn child(name: &str, dir: &TestDir) {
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

#[test]
fn the_process_ends_before_damage() {
    if let Ok(args) = std::env::var("INNODB_TEST_CHILD") {
        let (name, path) = args.split_once(' ').unwrap();
        return child(name, &TestDir::existing(PathBuf::from(path), 16384));
    }
    let dir = TestDir::new("abort", 16384);
    let srv = dir.start();
    create_space(SPACE, "./t/a.ibd");
    let root = btr_create(&mut mtr_t::start(), DICT_CLUSTERED | DICT_UNIQUE, SPACE, 11, true);
    assert_eq!(root, Ok(ROOT));
    srv.shutdown().unwrap();
    for name in ["panic", "full"] {
        let mut c = Command::new(std::env::current_exe().unwrap());
        c.env("INNODB_TEST_CHILD", format!("{name} {}", dir.path.display()));
        c.args(["the_process_ends_before_damage", "--exact", "--nocapture"]);
        let done = c.output().unwrap();
        let err = String::from_utf8_lossy(&done.stderr);
        assert_eq!(done.status.signal(), Some(libc::SIGABRT), "{name}: {err}");
        let sure: u32 = std::fs::read_to_string(dir.path.join("sure")).unwrap().parse().unwrap();
        let srv = dir.start();
        innodb::fil0fil::fil_ibd_open(SPACE, "t/a", "./t/a.ibd").unwrap();
        // By itself: an assertion that fails beside the open mini-transaction would end this process, too.
        let n = count_up(&mut mtr_t::start());
        assert_eq!(n, sure + 1, "{name}");
        srv.shutdown().unwrap();
    }
}
