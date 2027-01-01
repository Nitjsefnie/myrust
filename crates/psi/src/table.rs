// Copyright (c) 2010, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/perfschema/pfs_instr_class.cc (PFS_table_share), pfs_instr.cc (PFS_table),
// pfs.cc (the waits for tables).

//! The tables that are in use, how often their rows were read and changed, and how long they were waited for.

use crate::stat::{Aggregate, SingleStat, TableIoStat};
use crate::{Key, WaitLocker, WaitObject, current_thread, lookup_setup_object, setup_objects_version, start_wait};
use parking_lot::Mutex;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Weak};

/// `MAX_INDEXES`: what is done without an index
pub const NO_INDEX: usize = usize::MAX;

/// `PSI_table_io_operation`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TableIo {
    Fetch,
    Write,
    Update,
    Delete,
}

/// `PFS_TL_LOCK_TYPE`: how a table is locked, in the order of the columns
pub const TABLE_LOCKS: [&str; 11] = [
    "read normal",
    "read with shared locks",
    "read high priority",
    "read no insert",
    "read external",
    "write allow write",
    "write concurrent insert",
    "write low priority",
    "write normal",
    "write external",
    "",
];

/// `PFS_TL_NONE`, in place of an index of [`TABLE_LOCKS`]
pub const NO_LOCK: u32 = u32::MAX;

/// The sums of a table: for each of its indexes, without an index, and for each kind of lock
#[derive(Clone, Debug, Default)]
pub struct TableStat {
    pub no_index: TableIoStat,
    pub indexes: Vec<TableIoStat>,
    pub locks: [SingleStat; 10],
}

impl Aggregate for TableStat {
    fn aggregate(&mut self, other: &TableStat) {
        self.no_index.aggregate(&other.no_index);
        if self.indexes.len() < other.indexes.len() {
            self.indexes.resize(other.indexes.len(), TableIoStat::default());
        }
        for (own, other) in self.indexes.iter_mut().zip(&other.indexes) {
            own.aggregate(other);
        }
        for (own, other) in self.locks.iter_mut().zip(&other.locks) {
            own.aggregate(other);
        }
    }
}

impl TableStat {
    /// All reads and writes
    pub fn io(&self) -> TableIoStat {
        let mut all = self.no_index;
        self.indexes.iter().for_each(|index| all.aggregate(index));
        all
    }
}

/// `PFS_table_share`
#[derive(Debug)]
pub struct TableShareStat {
    pub is_temporary: bool,
    pub schema: Arc<[u8]>,
    pub name: Arc<[u8]>,
    pub index_names: Mutex<Vec<Arc<str>>>,
    /// Something was done without an index: only then is there a row for it.
    pub uses_no_index: AtomicBool,
    /// Of the handles that were closed
    pub stat: Mutex<TableStat>,
    enabled: AtomicBool,
    timed: AtomicBool,
    /// Of `setup_objects`, when it was looked up
    version: AtomicU32,
}

/// `PFS_table`: a table that somebody has open
#[derive(Debug)]
pub struct TableHandle {
    pub share: Arc<TableShareStat>,
    /// `OBJECT_INSTANCE_BEGIN`
    pub instance: u64,
    pub owner: Mutex<Option<(u64, u64)>>,
    pub stat: Mutex<TableStat>,
    /// The locks that it has: as an index of `TABLE_LOCKS`, or [`NO_LOCK`]
    pub internal_lock: AtomicU32,
    pub external_lock: AtomicU32,
}

type Shares = BTreeMap<(bool, Arc<[u8]>, Arc<[u8]>), Arc<TableShareStat>>;
static SHARES: Mutex<Shares> = Mutex::new(BTreeMap::new());
static HANDLES: Mutex<BTreeMap<u64, Weak<TableHandle>>> = Mutex::new(BTreeMap::new());
static NEXT_INSTANCE: AtomicU64 = AtomicU64::new(1);
pub static MAX_TABLE_SHARES: AtomicUsize = AtomicUsize::new(usize::MAX);
pub static MAX_TABLE_HANDLES: AtomicUsize = AtomicUsize::new(usize::MAX);
pub static TABLE_SHARE_LOST: AtomicU64 = AtomicU64::new(0);
pub static TABLE_HANDLE_LOST: AtomicU64 = AtomicU64::new(0);

static TABLE_IO: Key = Key::new("wait/io/table/sql/handler");
static TABLE_LOCK: Key = Key::new("wait/lock/table/sql/handler");

/// `get_table_share`: a table is known from when it is made or opened first. `None`: nobody measures tables.
pub fn get_table_share(
    is_temporary: bool,
    schema: &str,
    name: &str,
    index_names: impl Iterator<Item = Arc<str>>,
) -> Option<Arc<TableShareStat>> {
    let is_on = [&TABLE_IO, &TABLE_LOCK]
        .iter()
        .any(|key| key.class().is_some_and(|class| class.is_enabled()));
    if !is_on {
        return None;
    }
    let key: (bool, Arc<[u8]>, Arc<[u8]>) = (is_temporary, schema.as_bytes().into(), name.as_bytes().into());
    let mut shares = SHARES.lock();
    Some(match shares.get(&key) {
        Some(share) => {
            // `set_keys`
            *share.index_names.lock() = index_names.collect();
            share.clone()
        }
        None if shares.len() >= MAX_TABLE_SHARES.load(Relaxed) => {
            TABLE_SHARE_LOST.fetch_add(1, Relaxed);
            return None;
        }
        None => {
            let share = Arc::new(TableShareStat {
                is_temporary,
                schema: key.1.clone(),
                name: key.2.clone(),
                index_names: Mutex::new(index_names.collect()),
                uses_no_index: AtomicBool::new(false),
                stat: Mutex::default(),
                enabled: AtomicBool::new(false),
                timed: AtomicBool::new(false),
                version: AtomicU32::new(u32::MAX),
            });
            shares.insert(key, share.clone());
            share
        }
    })
}

/// `open_table`
pub fn open_table(
    is_temporary: bool,
    schema: &str,
    name: &str,
    index_names: impl Iterator<Item = Arc<str>>,
) -> Option<Arc<TableHandle>> {
    let share = get_table_share(is_temporary, schema, name, index_names)?;
    let mut handles = HANDLES.lock();
    if handles.len() >= MAX_TABLE_HANDLES.load(Relaxed) {
        TABLE_HANDLE_LOST.fetch_add(1, Relaxed);
        return None;
    }
    let handle = Arc::new(TableHandle {
        share,
        instance: NEXT_INSTANCE.fetch_add(1, Relaxed),
        owner: Mutex::new(None),
        stat: Mutex::default(),
        internal_lock: AtomicU32::new(NO_LOCK),
        external_lock: AtomicU32::new(NO_LOCK),
    });
    handles.insert(handle.instance, Arc::downgrade(&handle));
    drop(handles);
    handle.bind();
    Some(handle)
}

/// `drop_table_share`
pub fn drop_table_share(is_temporary: bool, schema: &str, name: &str) {
    SHARES
        .lock()
        .remove(&(is_temporary, schema.as_bytes().into(), name.as_bytes().into()));
}

pub fn table_shares() -> Vec<Arc<TableShareStat>> {
    SHARES.lock().values().cloned().collect()
}

pub fn table_handles() -> Vec<Arc<TableHandle>> {
    HANDLES.lock().values().filter_map(Weak::upgrade).collect()
}

impl TableShareStat {
    /// What `setup_objects` says: whether it is measured, and timed
    fn is_measured(&self) -> (bool, bool) {
        let version = setup_objects_version();
        if self.version.load(Relaxed) != version {
            let object_type = "TABLE";
            let (enabled, timed) = match self.is_temporary {
                true => (true, true),
                false => lookup_setup_object(object_type, &self.schema, &self.name),
            };
            self.enabled.store(enabled, Relaxed);
            self.timed.store(timed, Relaxed);
            self.version.store(version, Relaxed);
        }
        (self.enabled.load(Relaxed), self.timed.load(Relaxed))
    }

    pub fn is_enabled(&self) -> bool {
        self.is_measured().0
    }

    /// `OBJECT_TYPE`
    pub fn object_type(&self) -> &'static str {
        if self.is_temporary { "TEMPORARY TABLE" } else { "TABLE" }
    }

    /// The sums, with those of the handles that are open
    pub fn all(self: &Arc<Self>, handles: &[Arc<TableHandle>]) -> TableStat {
        let mut all = self.stat.lock().clone();
        for handle in handles.iter().filter(|h| Arc::ptr_eq(&h.share, self)) {
            all.aggregate(&handle.stat.lock());
        }
        all
    }
}

impl TableHandle {
    /// `rebind_table`: the session that runs has it now.
    pub fn bind(&self) {
        let owner = current_thread().map(|t| (t.thread_internal_id, t.events.lock().current_event_id()));
        *self.owner.lock() = owner;
    }

    /// `unbind_table`: it waits in the cache for the next one.
    pub fn unbind(&self) {
        *self.owner.lock() = None;
        let stat = std::mem::take(&mut *self.stat.lock());
        self.share.stat.lock().aggregate(&stat);
    }

    fn object(&self, index: usize) -> WaitObject {
        WaitObject {
            object_type: Some(self.share.object_type()),
            schema: Some(self.share.schema.clone()),
            name: Some(self.share.name.clone()),
            index_name: self.share.index_names.lock().get(index).cloned(),
            instance: self.instance,
        }
    }

    /// `start_table_io_wait`. `None`: it is not measured.
    #[inline]
    #[track_caller]
    pub fn start_io(&self, operation: TableIo, index: usize) -> Option<WaitLocker> {
        if !self.share.is_enabled() {
            return None;
        }
        let name = match operation {
            TableIo::Fetch => "fetch",
            TableIo::Write => "insert",
            TableIo::Update => "update",
            TableIo::Delete => "delete",
        };
        start_wait(TABLE_IO.class(), name, || self.object(index))
    }

    /// `end_table_io_wait`
    pub fn end_io(&self, locker: WaitLocker, operation: TableIo, index: usize, rows: u64) {
        let time = locker.end(rows, Some(rows));
        self.add_io(operation, index, rows, time);
    }

    /// Rows that were read one after the other (`start_psi_batch_mode`): one wait for all, which began at `start`.
    pub fn count_batch(&self, index: usize, rows: u64, start: u64) {
        if self.share.is_enabled()
            && let Some(time) = crate::count_wait(TABLE_IO.class(), rows, start)
        {
            self.add_io(TableIo::Fetch, index, rows, time);
        }
    }

    fn add_io(&self, operation: TableIo, index: usize, rows: u64, time: Option<u64>) {
        let time = time.filter(|_| self.share.timed.load(Relaxed));
        let mut stat = self.stat.lock();
        let stat = match index {
            NO_INDEX => {
                self.share.uses_no_index.store(true, Relaxed);
                &mut stat.no_index
            }
            index => {
                if stat.indexes.len() <= index {
                    stat.indexes.resize(index + 1, TableIoStat::default());
                }
                &mut stat.indexes[index]
            }
        };
        let stat = match operation {
            TableIo::Fetch => &mut stat.fetch,
            TableIo::Write => &mut stat.insert,
            TableIo::Update => &mut stat.update,
            TableIo::Delete => &mut stat.delete,
        };
        stat.add(rows, time);
    }

    /// `start_table_lock_wait`, `end_table_lock_wait`. `lock` is an index of `TABLE_LOCKS`, of an external lock or of one that `thr_lock` gives.
    #[track_caller]
    pub fn lock_wait<R>(&self, lock: usize, wait: impl FnOnce() -> R) -> R {
        let held = if matches!(TABLE_LOCKS[lock], "read external" | "write external") {
            &self.external_lock
        } else {
            &self.internal_lock
        };
        held.store(lock as u32, Relaxed);
        let locker = match self.share.is_enabled() {
            true => start_wait(TABLE_LOCK.class(), TABLE_LOCKS[lock], || self.object(NO_INDEX)),
            false => None,
        };
        let result = wait();
        if let Some(locker) = locker {
            let time = locker.end(1, None);
            self.stat.lock().locks[lock].add(1, time);
        }
        result
    }
}

impl Drop for TableHandle {
    /// `close_table`
    fn drop(&mut self) {
        HANDLES.lock().remove(&self.instance);
        let stat = std::mem::take(&mut *self.stat.lock());
        self.share.stat.lock().aggregate(&stat);
    }
}
