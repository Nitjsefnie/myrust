// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/mysqld.cc (my_init_signals, signal_hand),
// sql/conn_handler/socket_connection.cc, mysys/my_file.cc, mysys/my_system.cc.

//! System calls that the standard library does not have. Each call gets pointers to values on the stack that live as long
//! as it runs, and keeps none.

#![allow(unsafe_code)]

use std::os::fd::RawFd;

fn signal_set(signals: &[i32]) -> libc::sigset_t {
    // SAFETY: a sigset_t is plain data, and sigemptyset makes it valid.
    unsafe {
        let mut set = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for &s in signals {
            libc::sigaddset(&mut set, s);
        }
        set
    }
}

/// `my_init_signals`, but for the fatal ones: blocks the signals of `wait_for_signal` in this thread and those it makes,
/// and ignores SIGPIPE. `sigint` leaves Ctrl-C to a debugger or a terminal.
pub fn my_init_signals(sigint: bool) {
    let mut blocked = vec![
        libc::SIGQUIT,
        libc::SIGHUP,
        libc::SIGTERM,
        libc::SIGTSTP,
        libc::SIGUSR1,
        libc::SIGUSR2,
    ];
    if !sigint {
        blocked.push(libc::SIGINT);
    }
    let set = signal_set(&blocked);
    // SAFETY: see the head of the file; no handler is installed.
    unsafe {
        libc::pthread_sigmask(libc::SIG_SETMASK, &set, std::ptr::null_mut());
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
}

/// `sigwaitinfo`: the next of the blocked signals, and whether another process sent it.
pub fn wait_for_signal() -> (i32, bool) {
    let set = signal_set(&[libc::SIGTERM, libc::SIGQUIT, libc::SIGHUP, libc::SIGUSR1, libc::SIGUSR2]);
    loop {
        // SAFETY: see the head of the file; a siginfo_t is plain data, and `si_pid` is set for signals of `kill`.
        unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            let signal = libc::sigwaitinfo(&set, &mut info);
            if signal > 0 {
                return (signal, info.si_pid() != libc::getpid());
            }
        }
    }
}

/// `my_set_max_open_files`: raises the limit of open files to `wanted` if it can, and returns what it is then.
pub fn set_max_open_files(wanted: u64) -> u64 {
    // SAFETY: see the head of the file.
    unsafe {
        let mut limit: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) != 0 {
            return wanted;
        }
        if limit.rlim_cur == libc::RLIM_INFINITY || limit.rlim_cur >= wanted {
            return limit.rlim_cur.min(u32::MAX.into());
        }
        let old = limit.rlim_cur;
        limit = libc::rlimit {
            rlim_cur: wanted,
            rlim_max: wanted.max(limit.rlim_max),
        };
        if libc::setrlimit(libc::RLIMIT_NOFILE, &limit) == 0 {
            wanted
        } else {
            old
        }
    }
}

/// No limit for the file with the memory of a crash: `--core-file`.
pub fn allow_core_files() -> bool {
    let limit = libc::rlimit {
        rlim_cur: libc::RLIM_INFINITY,
        rlim_max: libc::RLIM_INFINITY,
    };
    // SAFETY: see the head of the file.
    unsafe { libc::setrlimit(libc::RLIMIT_CORE, &limit) == 0 }
}

/// `my_num_vcpus`
pub fn num_vcpus() -> u32 {
    // SAFETY: see the head of the file; the size is the one of the set.
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        if libc::sched_getaffinity(0, size_of::<libc::cpu_set_t>(), &mut set) != 0 {
            return 1;
        }
        libc::CPU_COUNT(&set) as u32
    }
}

/// `my_physical_memory`, in bytes.
pub fn physical_memory() -> u64 {
    // SAFETY: takes numbers only.
    let (pages, size) = unsafe { (libc::sysconf(libc::_SC_PHYS_PAGES), libc::sysconf(libc::_SC_PAGESIZE)) };
    pages.max(0) as u64 * size.max(0) as u64
}

/// `umask(~my_umask & 0666)`: a new file is for the owner, and to be read by the group.
pub fn set_umask() {
    // SAFETY: takes numbers only.
    unsafe { libc::umask(0o026) };
}

/// Waits until one of the sockets has something to accept or read; returns their places.
pub fn poll_readable(fds: &[RawFd]) -> Vec<usize> {
    let mut polled: Vec<libc::pollfd> = fds
        .iter()
        .map(|&fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();
    // SAFETY: the pointer and the length are those of the vector.
    unsafe { libc::poll(polled.as_mut_ptr(), polled.len() as libc::nfds_t, -1) };
    let ready = polled.iter().enumerate().filter(|(_, p)| p.revents != 0);
    ready.map(|(i, _)| i).collect()
}
