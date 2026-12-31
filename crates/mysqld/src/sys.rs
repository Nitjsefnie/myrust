// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/mysqld.cc (my_init_signals, signal_hand, set_user), sql/mysqld_daemon.cc,
// sql/conn_handler/socket_connection.cc, mysys/my_file.cc, mysys/my_system.cc.

//! System calls that the standard library does not have. Each call gets pointers to values on the stack that live as long
//! as it runs, and keeps none.

#![allow(unsafe_code)]

use std::ffi::CString;
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, RawFd};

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

/// Numbers of a user and its group.
#[derive(Clone, Copy, Debug)]
pub struct UserInfo {
    pub uid: u32,
    pub gid: u32,
}

/// `geteuid`
pub fn effective_user() -> u32 {
    // SAFETY: takes nothing.
    unsafe { libc::geteuid() }
}

/// `my_getpwnam`, and for a number `my_getpwuid`. Only the thread of the start asks, so the static result is its own.
pub fn find_user(name: &str) -> Option<UserInfo> {
    let c_name = CString::new(name).ok()?;
    // SAFETY: the name ends with a zero; the result is read before any other call.
    unsafe {
        let mut found = libc::getpwnam(c_name.as_ptr());
        if found.is_null()
            && let Ok(uid) = name.parse()
        {
            found = libc::getpwuid(uid);
        }
        found.as_ref().map(|p| UserInfo {
            uid: p.pw_uid,
            gid: p.pw_gid,
        })
    }
}

/// `set_user`: the process goes on as this user, for good. The first of the calls that fails is named.
pub fn set_user(name: &str, user: UserInfo) -> Result<(), (&'static str, io::Error)> {
    let c_name = CString::new(name).unwrap_or_default();
    // SAFETY: the name ends with a zero; there is one thread only.
    unsafe {
        libc::initgroups(c_name.as_ptr(), user.gid);
        if libc::setgid(user.gid) == -1 {
            return Err(("setgid", io::Error::last_os_error()));
        }
        if libc::setuid(user.uid) == -1 {
            return Err(("setuid", io::Error::last_os_error()));
        }
        // Without it a process that was another user's writes no file with its memory.
        libc::prctl(libc::PR_SET_DUMPABLE, 1);
    }
    Ok(())
}

/// `mysqld_daemonize`: a grandchild without a terminal goes on. The process that was started waits until it is told how
/// the start went (`signal_parent`).
pub enum Daemonized {
    /// The first process: `true` when the server runs.
    Launcher(bool),
    Daemon(File),
}

pub fn daemonize() -> io::Result<Daemonized> {
    let (mut reader, writer) = io::pipe()?;
    // SAFETY: there is one thread only, so a child has everything the parent had. `_exit` runs no handler twice.
    unsafe {
        match libc::fork() {
            -1 => return Err(io::Error::last_os_error()),
            0 => {}
            child => {
                drop(writer);
                let mut status = 0;
                while libc::waitpid(child, &mut status, 0) == -1
                    && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
                {}
                let mut answer = [0];
                return Ok(Daemonized::Launcher(reader.read(&mut answer)? == 1 && answer[0] == 1));
            }
        }
        drop(reader);
        let null = File::open("/dev/null")?;
        if libc::dup2(null.as_raw_fd(), 0) != 0 || libc::setsid() == -1 {
            libc::_exit(1);
        }
        match libc::fork() {
            0 => Ok(Daemonized::Daemon(File::from(std::os::fd::OwnedFd::from(writer)))),
            -1 => libc::_exit(1),
            _ => libc::_exit(0),
        }
    }
}

/// Waits until one of the sockets has something to accept or read; returns their places.
pub fn poll_readable(fds: &[RawFd]) -> io::Result<Vec<usize>> {
    let mut polled: Vec<libc::pollfd> = fds
        .iter()
        .map(|&fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();
    // SAFETY: the pointer and the length are those of the vector.
    if unsafe { libc::poll(polled.as_mut_ptr(), polled.len() as libc::nfds_t, -1) } < 0 {
        let e = io::Error::last_os_error();
        return if e.kind() == io::ErrorKind::Interrupted {
            Ok(Vec::new())
        } else {
            Err(e)
        };
    }
    let ready = polled.iter().enumerate().filter(|(_, p)| p.revents != 0);
    Ok(ready.map(|(i, _)| i).collect())
}

/// Sets how many clients may wait to be accepted: the standard library listens with a number of its own, and Linux takes
/// the last one.
pub fn listen(socket: &impl AsRawFd, backlog: i32) -> io::Result<()> {
    // SAFETY: takes numbers only; the socket is open as long as it is borrowed.
    match unsafe { libc::listen(socket.as_raw_fd(), backlog) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// `kill(pid, 0)`: there is such a process, and it is one of the same user.
pub fn process_exists(pid: u32) -> bool {
    // SAFETY: takes numbers only, and signal 0 is none.
    libc::pid_t::try_from(pid).is_ok_and(|pid| unsafe { libc::kill(pid, 0) } == 0)
}

/// `setns`: this thread's sockets are made in that network namespace from now on.
pub fn set_network_namespace(namespace: &File) -> io::Result<()> {
    // SAFETY: takes numbers only; the file is open as long as it is borrowed.
    match unsafe { libc::setns(namespace.as_raw_fd(), libc::CLONE_NEWNET) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}
