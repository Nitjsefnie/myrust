// Copyright (c) 2008, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/perfschema/pfs_instr.cc (PFS_socket), pfs.cc (the waits for sockets).

//! The sockets that are open, and what was read from and written to them.

use crate::stat::{Aggregate, ByteStat, IoStat, PerClass, SingleStat};
use crate::{InstrClass, Key, PfsThread, WaitLocker, WaitObject, current_thread, start_wait};
use parking_lot::Mutex;
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Weak};

/// `PSI_socket_operation`, as far as there are any
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SocketOperation {
    Connect,
    Recv,
    Send,
    Opt,
    Shutdown,
    Select,
}

impl SocketOperation {
    fn name(self) -> &'static str {
        match self {
            SocketOperation::Connect => "connect",
            SocketOperation::Recv => "recv",
            SocketOperation::Send => "send",
            SocketOperation::Opt => "opt",
            SocketOperation::Shutdown => "shutdown",
            SocketOperation::Select => "select",
        }
    }
}

/// `PFS_socket`
#[derive(Debug)]
pub struct PfsSocket {
    pub class: &'static InstrClass,
    /// `OBJECT_INSTANCE_BEGIN`
    pub instance: u64,
    pub fd: i32,
    /// `None`: it is a file.
    pub address: Option<SocketAddr>,
    pub is_idle: AtomicBool,
    owner: Mutex<Weak<PfsThread>>,
    stat: Mutex<IoStat>,
}

static SOCKETS: Mutex<BTreeMap<u64, Arc<PfsSocket>>> = Mutex::new(BTreeMap::new());
/// `PFS_socket_class::m_socket_stat`: of the sockets that were closed
static CLOSED: Mutex<Option<PerClass<IoStat>>> = Mutex::new(None);
static NEXT_INSTANCE: AtomicU64 = AtomicU64::new(1);

/// `PSI_socket`: a socket for as long as it is open. Without one nobody measures it.
#[derive(Debug, Default)]
pub struct SocketInstr(Option<Arc<PfsSocket>>);

impl SocketInstr {
    /// `init_socket`
    pub fn new(key: &Key, fd: i32, address: Option<SocketAddr>) -> SocketInstr {
        let socket = key.class().map(|class| {
            Arc::new(PfsSocket {
                class,
                instance: NEXT_INSTANCE.fetch_add(1, Relaxed),
                fd,
                address,
                is_idle: AtomicBool::new(false),
                owner: Mutex::default(),
                stat: Mutex::default(),
            })
        });
        if let Some(socket) = &socket {
            SOCKETS.lock().insert(socket.instance, socket.clone());
        }
        SocketInstr(socket)
    }

    /// `set_socket_thread_owner`: the thread that runs
    pub fn set_thread_owner(&self) {
        if let Some(socket) = &self.0 {
            *socket.owner.lock() = current_thread().map_or(Weak::new(), |thread| Arc::downgrade(&thread));
        }
    }

    /// `set_socket_state`. While it is idle nobody takes the time.
    pub fn set_idle(&self, on: bool) {
        if let Some(socket) = &self.0 {
            socket.is_idle.store(on, Relaxed);
        }
    }

    /// Does `run`, which tells how many bytes it has read or written.
    #[inline]
    #[track_caller]
    pub fn measure<T>(&self, operation: SocketOperation, run: impl FnOnce() -> T, bytes: fn(&T) -> usize) -> T {
        match &self.0 {
            Some(socket) if socket.class.is_enabled() => {
                let object = || WaitObject {
                    object_type: Some("SOCKET"),
                    name: Some(socket.name().into_bytes().into()),
                    instance: socket.instance,
                    ..WaitObject::default()
                };
                let locker = start_wait(Some(socket.class), operation.name(), object);
                let done = run();
                if let Some(locker) = locker {
                    socket.count(operation, locker, bytes(&done) as u64);
                }
                done
            }
            _ => run(),
        }
    }
}

/// `destroy_socket`
impl Drop for SocketInstr {
    fn drop(&mut self) {
        let Some(socket) = self.0.take() else { return };
        SOCKETS.lock().remove(&socket.instance);
        let stat = *socket.stat.lock();
        CLOSED
            .lock()
            .get_or_insert_default()
            .of(socket.class.index)
            .aggregate(&stat);
        if let Some(thread) = socket.owner() {
            let waits = &mut thread.events.lock().stats.waits;
            waits.of(socket.class.index).aggregate(&stat.sum_waits());
        }
    }
}

impl PfsSocket {
    pub fn owner(&self) -> Option<Arc<PfsThread>> {
        self.owner.lock().upgrade()
    }

    /// As `OBJECT_NAME` has it; a Unix socket has neither address nor port.
    fn name(&self) -> String {
        self.address.map_or(":0".into(), |a| format!("{}:{}", a.ip(), a.port()))
    }

    pub fn stat(&self) -> IoStat {
        *self.stat.lock()
    }

    /// `end_socket_wait`
    fn count(&self, operation: SocketOperation, locker: WaitLocker, bytes: u64) {
        let time = locker
            .end_uncounted(Some(bytes))
            .filter(|_| !self.is_idle.load(Relaxed));
        let mut stat = self.stat.lock();
        let sum: &mut ByteStat = match operation {
            SocketOperation::Recv => &mut stat.read,
            SocketOperation::Send => &mut stat.write,
            _ => &mut stat.misc,
        };
        sum.waits.add(1, time);
        sum.bytes += bytes;
    }
}

impl IoStat {
    /// `sum_waits`
    pub fn sum_waits(&self) -> SingleStat {
        let mut sum = self.misc.waits;
        sum.aggregate(&self.read.waits);
        sum.aggregate(&self.write.waits);
        sum
    }
}

pub fn sockets() -> Vec<Arc<PfsSocket>> {
    SOCKETS.lock().values().cloned().collect()
}

/// All sockets of an instrument, those that were closed with them
pub fn socket_class_stat(class: &InstrClass) -> IoStat {
    let closed = CLOSED.lock().as_ref().and_then(|c| c.get(class.index).copied());
    let mut sum = closed.unwrap_or_default();
    for socket in sockets().iter().filter(|socket| std::ptr::eq(socket.class, class)) {
        sum.aggregate(&socket.stat());
    }
    sum
}

/// `reset_socket_instance_io`
pub fn reset_socket_instances() {
    sockets()
        .iter()
        .for_each(|socket| *socket.stat.lock() = IoStat::default());
}

/// `reset_socket_class_io`
pub fn reset_socket_classes() {
    *CLOSED.lock() = None;
}
