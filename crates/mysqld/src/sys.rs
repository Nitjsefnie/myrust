// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/mysqld.cc (my_init_signals, signal_hand), sql/conn_handler/socket_connection.cc.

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

const HANDLED: [i32; 4] = [libc::SIGTERM, libc::SIGQUIT, libc::SIGHUP, libc::SIGUSR2];

/// Blocks the signals of `wait_for_signal` in this thread and those it makes, and ignores SIGPIPE.
pub fn block_signals() {
    let set = signal_set(&HANDLED);
    // SAFETY: see the head of the file; no handler is installed.
    unsafe {
        libc::pthread_sigmask(libc::SIG_SETMASK, &set, std::ptr::null_mut());
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
}

/// `sigwaitinfo`: the next of the blocked signals.
pub fn wait_for_signal() -> i32 {
    let set = signal_set(&HANDLED);
    let mut signal = 0;
    // SAFETY: see the head of the file.
    unsafe { libc::sigwait(&set, &mut signal) };
    signal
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
