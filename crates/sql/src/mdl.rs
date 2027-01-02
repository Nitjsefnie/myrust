// Copyright (c) 2007, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/mdl.cc, sql/mdl.h.

//! Metadata locks: on the names of schemas, tables and the like, so that nothing changes while a statement or a transaction uses it.
//!
//! The locks lie in shards by their key. A session that has to wait looks for a deadlock with all shards locked, which only
//! those that wait pay for.
//!
//! shortcut: `max_write_lock_count` does not limit how long the many shared locks hold back a few; its default is no limit either.

use errors::{ER_LOCK_DEADLOCK, ER_LOCK_WAIT_TIMEOUT};
use handler::TableShare;
use parking_lot::{Condvar, Mutex, MutexGuard};
use session::stages::*;
use session::{KilledState, Reported, Slot, Thd};
use std::collections::HashMap;
use std::hash::{BuildHasher, RandomState};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

/// `MDL_key::enum_mdl_namespace`
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Namespace {
    Global,
    BackupLock,
    Tablespace,
    Schema,
    Table,
    Function,
    Procedure,
    Library,
    Trigger,
    Event,
    Commit,
    UserLevelLock,
    LockingService,
    Srid,
    AclCache,
    ColumnStatistics,
    ResourceGroups,
    ForeignKey,
    CheckConstraint,
}

impl Namespace {
    /// Only `IntentionExclusive`, `Shared` and `Exclusive` are taken there (`MDL_scoped_lock`).
    fn is_scoped(self) -> bool {
        use Namespace::*;
        matches!(
            self,
            Global | BackupLock | Tablespace | Schema | Commit | ResourceGroups
        )
    }
}

impl Namespace {
    /// `m_namespace_to_wait_state_name`
    fn wait_stage(self) -> Stage {
        use Namespace::*;
        match self {
            Global => waiting_for_global_read_lock,
            BackupLock => waiting_for_backup_lock,
            Tablespace => waiting_for_tablespace_metadata_lock,
            Schema => waiting_for_schema_metadata_lock,
            Table => waiting_for_table_metadata_lock,
            Function => waiting_for_stored_function_metadata_lock,
            Procedure => waiting_for_stored_procedure_metadata_lock,
            Library => waiting_for_library_metadata_lock,
            Trigger => waiting_for_trigger_metadata_lock,
            Event => waiting_for_event_metadata_lock,
            Commit => waiting_for_commit_lock,
            UserLevelLock => user_lock,
            LockingService => waiting_for_locking_service_lock,
            Srid => waiting_for_spatial_reference_system_lock,
            AclCache => waiting_for_acl_cache_lock,
            ColumnStatistics => waiting_for_column_statistics_lock,
            ResourceGroups => waiting_for_resource_groups_metadata_lock,
            ForeignKey => waiting_for_foreign_key_metadata_lock,
            CheckConstraint => waiting_for_check_constraint_metadata_lock,
        }
    }
}

/// `MDL_key`: the namespace, the schema and the name, as they are compared.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MdlKey {
    pub namespace: Namespace,
    pub db: String,
    pub name: String,
}

pub use handler::MdlType;

/// `enum_mdl_duration`
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum MdlDuration {
    Statement,
    Transaction,
    /// Until it is released by name.
    Explicit,
}

/// `MDL_request`
#[derive(Clone, Debug)]
pub struct MdlRequest {
    pub key: MdlKey,
    pub type_: MdlType,
    pub duration: MdlDuration,
}

impl MdlRequest {
    pub fn new(namespace: Namespace, db: &str, name: &str, type_: MdlType, duration: MdlDuration) -> MdlRequest {
        MdlRequest {
            key: MdlKey {
                namespace,
                db: db.into(),
                name: name.into(),
            },
            type_,
            duration,
        }
    }
}

const fn bits(types: &[MdlType]) -> u16 {
    let (mut map, mut i) = (0, 0);
    while i < types.len() {
        map |= 1 << types[i] as u8;
        i += 1;
    }
    map
}

use MdlType::{
    Exclusive as X, IntentionExclusive as IX, Shared as S, SharedNoReadWrite as SNRW, SharedNoWrite as SNW,
    SharedRead as SR, SharedReadOnly as SRO, SharedUpgradable as SU, SharedWrite as SW, SharedWriteLowPrio as SWLP,
};

/// `m_granted_incompatible` of `m_object_lock_strategy`, by the type that is asked for.
static OBJECT_GRANTED: [u16; 11] = [
    0,
    bits(&[X]),
    bits(&[X]),
    bits(&[X, SNRW]),
    bits(&[X, SNRW, SNW, SRO]),
    bits(&[X, SNRW, SNW, SRO]),
    bits(&[X, SNRW, SNW, SU]),
    bits(&[X, SNRW, SWLP, SW]),
    bits(&[X, SNRW, SNW, SU, SWLP, SW]),
    bits(&[X, SNRW, SNW, SRO, SU, SWLP, SW, SR]),
    bits(&[X, SNRW, SNW, SRO, SU, SWLP, SW, SR, MdlType::SharedHighPrio, S]),
];
/// `m_waiting_incompatible[0]`
static OBJECT_WAITING: [u16; 11] = [
    0,
    bits(&[X]),
    0,
    bits(&[X, SNRW]),
    bits(&[X, SNRW, SNW]),
    bits(&[X, SNRW, SNW, SRO]),
    bits(&[X]),
    bits(&[X, SNRW, SW]),
    bits(&[X]),
    bits(&[X]),
    0,
];

/// `incompatible_granted_types_bitmap`, `incompatible_waiting_types_bitmap`
fn incompatible(namespace: Namespace, type_: MdlType, waiting: bool) -> u16 {
    if !namespace.is_scoped() {
        return if waiting { &OBJECT_WAITING } else { &OBJECT_GRANTED }[type_ as usize];
    }
    match (type_, waiting) {
        (IX, _) => bits(&[X, S]),
        (S, false) => bits(&[X, IX]),
        (S, true) => bits(&[X]),
        (_, false) => bits(&[X, S, IX]),
        (_, true) => 0,
    }
}

/// `MDL_wait::enum_wait_status`
#[derive(Clone, Copy, PartialEq, Eq)]
enum WaitStatus {
    Empty,
    Granted,
    Victim,
}

/// What other sessions see of one that waits.
struct Waiter {
    thread_id: u32,
    status: Mutex<WaitStatus>,
    cond: Condvar,
    /// `m_waiting_for`; for a lock read and changed with its shard locked.
    waiting_for: Mutex<Option<WaitingFor>>,
}

/// `MDL_wait_for_subgraph`
#[derive(Clone)]
enum WaitingFor {
    Lock(MdlKey, MdlType),
    /// `Wait_for_flush`: until nobody has the table open. The key is that of its name, which each of them has locked.
    Flush(MdlKey, Arc<TableShare>, u32),
}

struct Ticket {
    owner: Arc<Waiter>,
    type_: MdlType,
    duration: MdlDuration,
}

/// `MDL_lock`
#[derive(Default)]
struct Lock {
    granted: Vec<Ticket>,
    /// In the order in which they came.
    waiting: Vec<Ticket>,
}

type Shard = HashMap<MdlKey, Lock>;

/// `MDL_map`
struct Map {
    shards: [Mutex<Shard>; 64],
    hasher: RandomState,
}

static LOCKS: LazyLock<Map> = LazyLock::new(|| Map {
    shards: std::array::from_fn(|_| Mutex::default()),
    hasher: RandomState::new(),
});

impl Map {
    fn place(&self, key: &MdlKey) -> usize {
        self.hasher.hash_one(key) as usize % self.shards.len()
    }

    fn shard(&self, key: &MdlKey) -> MutexGuard<'_, Shard> {
        self.shards[self.place(key)].lock()
    }
}

impl Lock {
    /// `can_grant_lock`: whether nothing that waits goes before it, and nobody else has what it cannot stand beside.
    fn can_grant(&self, key: &MdlKey, type_: MdlType, me: &Arc<Waiter>) -> bool {
        let (waiting, granted) = (
            incompatible(key.namespace, type_, true),
            incompatible(key.namespace, type_, false),
        );
        !self.waiting.iter().any(|t| waiting & 1 << t.type_ as u8 != 0)
            && !(self.granted.iter()).any(|t| granted & 1 << t.type_ as u8 != 0 && !Arc::ptr_eq(&t.owner, me))
    }

    /// `reschedule_waiters`
    fn reschedule_waiters(&mut self, key: &MdlKey) {
        let mut i = 0;
        while i < self.waiting.len() {
            let ticket = &self.waiting[i];
            if !self.can_grant(key, ticket.type_, &ticket.owner) {
                i += 1;
                continue;
            }
            let mut status = ticket.owner.status.lock();
            // A victim of a deadlock takes its ticket out itself.
            if *status == WaitStatus::Empty {
                *status = WaitStatus::Granted;
                ticket.owner.cond.notify_one();
                drop(status);
                let ticket = self.waiting.remove(i);
                self.granted.push(ticket);
            } else {
                drop(status);
                i += 1;
            }
        }
    }
}

pub const DEADLOCK_WEIGHT_DML: u32 = 25;
pub const DEADLOCK_WEIGHT_DDL: u32 = 100;

/// `DEADLOCK_WEIGHT_…`: who waits for a stronger lock goes on.
fn deadlock_weight(key: &MdlKey, type_: MdlType) -> u32 {
    match key.namespace {
        Namespace::UserLevelLock => 50,
        Namespace::Global => DEADLOCK_WEIGHT_DDL,
        Namespace::Commit => 0,
        _ if type_ >= SU => DEADLOCK_WEIGHT_DDL,
        _ => DEADLOCK_WEIGHT_DML,
    }
}

/// `visit_subgraph`: the sessions that the one waits for.
fn edges(lock: &Lock, node: &Arc<Waiter>, waiting_for: &WaitingFor) -> Option<Vec<Arc<Waiter>>> {
    let (key, type_) = match waiting_for {
        WaitingFor::Lock(key, type_) => (key, *type_),
        WaitingFor::Flush(_, share, _) => {
            let users = share.users.threads();
            let granted = lock.granted.iter().filter(|t| users.contains(&t.owner.thread_id));
            return Some(granted.map(|t| t.owner.clone()).collect());
        }
    };
    let own = lock.waiting.iter().position(|t| Arc::ptr_eq(&t.owner, node))?;
    let blocks = |list: &[Ticket], map: u16| -> Vec<Arc<Waiter>> {
        let blocks = |t: &&Ticket| map & 1 << t.type_ as u8 != 0 && !Arc::ptr_eq(&t.owner, node);
        list.iter().filter(blocks).map(|t| t.owner.clone()).collect()
    };
    let mut edges = blocks(&lock.granted, incompatible(key.namespace, type_, false));
    edges.extend(blocks(&lock.waiting[..own], incompatible(key.namespace, type_, true)));
    Some(edges)
}

/// `Deadlock_detection_visitor`: the session on a circle through `start` that gives up.
fn find_victim(shards: &[MutexGuard<Shard>], start: &Arc<Waiter>) -> Option<Arc<Waiter>> {
    /// `MAX_SEARCH_DEPTH`
    const MAX_SEARCH_DEPTH: usize = 32;
    fn visit(
        shards: &[MutexGuard<Shard>],
        start: &Arc<Waiter>,
        node: &Arc<Waiter>,
        depth: usize,
        seen: &mut Vec<*const Waiter>,
    ) -> Option<(Arc<Waiter>, u32)> {
        if *node.status.lock() != WaitStatus::Empty {
            return None;
        }
        let waiting_for = node.waiting_for.lock().clone()?;
        let (key, weight) = match &waiting_for {
            WaitingFor::Lock(key, type_) => (key, deadlock_weight(key, *type_)),
            WaitingFor::Flush(key, _, weight) => (key, *weight),
        };
        let me = (node.clone(), weight);
        if depth >= MAX_SEARCH_DEPTH {
            return Some(me);
        }
        let lock = shards[LOCKS.place(key)].get(key)?;
        for next in edges(lock, node, &waiting_for)? {
            if Arc::ptr_eq(&next, start) {
                return Some(me);
            }
            if seen.contains(&Arc::as_ptr(&next)) {
                continue;
            }
            seen.push(Arc::as_ptr(&next));
            if let Some(victim) = visit(shards, start, &next, depth + 1, seen) {
                return Some(if victim.1 >= me.1 { me } else { victim });
            }
        }
        None
    }
    visit(shards, start, start, 0, &mut Vec::new()).map(|v| v.0)
}

/// A lock that the session has.
#[derive(Clone, Debug)]
struct Held {
    key: MdlKey,
    type_: MdlType,
    duration: MdlDuration,
}

/// `MDL_context`: the locks of a session. The functions work on `&mut Thd`.
#[derive(Default)]
pub struct MdlContext {
    held: Vec<Held>,
    waiter: Option<Arc<Waiter>>,
}

impl Slot for MdlContext {}

/// The locks go with the session.
impl Drop for MdlContext {
    fn drop(&mut self) {
        self.release(|_| true);
    }
}

impl MdlContext {
    fn waiter(thd: &mut Thd) -> Arc<Waiter> {
        let thread_id = thd.shared.thread_id;
        let new = || {
            Arc::new(Waiter {
                thread_id,
                status: Mutex::new(WaitStatus::Empty),
                cond: Condvar::new(),
                waiting_for: Mutex::new(None),
            })
        };
        thd.slot::<MdlContext>().waiter.get_or_insert_with(new).clone()
    }

    /// `owns_equal_or_stronger_lock`
    pub fn owns_lock(thd: &mut Thd, key: &MdlKey, type_: MdlType) -> bool {
        let held = &thd.slot::<MdlContext>().held;
        held.iter().any(|h| h.key == *key && Self::covers(key, h.type_, type_))
    }

    /// `MDL_ticket::has_pending_conflicting_lock`: somebody waits for a lock on the name that one of this type keeps off.
    pub fn has_pending_conflicting_lock(key: &MdlKey, type_: MdlType) -> bool {
        let shard = LOCKS.shard(key);
        let conflicts = |t: &Ticket| incompatible(key.namespace, t.type_, false) & 1 << type_ as u8 != 0;
        shard.get(key).is_some_and(|lock| lock.waiting.iter().any(conflicts))
    }

    /// `has_stronger_or_equal_type`: `has` keeps off all that `wants` would.
    fn covers(key: &MdlKey, has: MdlType, wants: MdlType) -> bool {
        let (has, wants) = (
            incompatible(key.namespace, has, false),
            incompatible(key.namespace, wants, false),
        );
        has & wants == wants
    }

    /// `acquire_lock`, waiting for it `lock_wait_timeout` seconds at most.
    pub fn acquire_lock(thd: &mut Thd, request: &MdlRequest) -> Result<(), Reported> {
        let timeout = Duration::from_secs(thd.variables.lock_wait_timeout);
        if Self::acquire(thd, request, Some(timeout))? {
            return Ok(());
        }
        // `request_backoff_action`: only the end of the transaction lets go of the names that the others wait for.
        handler::mark_transaction_to_rollback(thd, true);
        Err(thd.my_error(ER_LOCK_DEADLOCK, &[]))
    }

    /// The same for who can make room: `false`, and no error, if the session was chosen as the victim of a deadlock.
    pub fn acquire_lock_or_back_off(thd: &mut Thd, request: &MdlRequest) -> Result<bool, Reported> {
        let timeout = Duration::from_secs(thd.variables.lock_wait_timeout);
        Self::acquire(thd, request, Some(timeout))
    }

    /// `try_acquire_lock`: `false` if it would have to wait.
    pub fn try_acquire_lock(thd: &mut Thd, request: &MdlRequest) -> Result<bool, Reported> {
        Self::acquire(thd, request, None)
    }

    /// `acquire_locks`: all of them or none, in the order of their keys, so that two sessions do not wait for each other.
    pub fn acquire_locks(thd: &mut Thd, mut requests: Vec<MdlRequest>) -> Result<(), Reported> {
        requests.sort_by(|a, b| a.key.cmp(&b.key).then(b.type_.cmp(&a.type_)));
        let before = thd.slot::<MdlContext>().held.len();
        for request in &requests {
            if let Err(reported) = Self::acquire_lock(thd, request) {
                let context = thd.slot::<MdlContext>();
                let mut number = 0;
                context.release(|_| {
                    number += 1;
                    number > before
                });
                return Err(reported);
            }
        }
        Ok(())
    }

    /// `false`: it would have to wait and may not, or is the victim of a deadlock.
    fn acquire(thd: &mut Thd, request: &MdlRequest, timeout: Option<Duration>) -> Result<bool, Reported> {
        let MdlRequest { key, type_, duration } = request;
        let context = thd.slot::<MdlContext>();
        // A lock that is there already serves, as long as it lasts.
        let serves = |h: &Held| h.key == *key && Self::covers(key, h.type_, *type_) && h.duration == *duration;
        if context.held.iter().any(serves) && *duration != MdlDuration::Explicit {
            return Ok(true);
        }
        // `clone_ticket`: one that lasts longer or shorter is copied, past all who wait for the name.
        let is_held = (context.held.iter()).any(|h| h.key == *key && Self::covers(key, h.type_, *type_));
        let me = Self::waiter(thd);
        let ticket = || Ticket {
            owner: me.clone(),
            type_: *type_,
            duration: *duration,
        };
        {
            let mut shard = LOCKS.shard(key);
            let lock = shard.entry(key.clone()).or_default();
            if is_held || lock.can_grant(key, *type_, &me) {
                lock.granted.push(ticket());
            } else {
                if timeout.is_none() {
                    return Ok(false);
                }
                *me.status.lock() = WaitStatus::Empty;
                *me.waiting_for.lock() = Some(WaitingFor::Lock(key.clone(), *type_));
                lock.waiting.push(ticket());
            }
        }
        let waits = me.waiting_for.lock().is_some();
        if waits && !Self::wait(thd, &me, key, timeout.unwrap_or_default())? {
            return Ok(false);
        }
        thd.slot::<MdlContext>().held.push(Held {
            key: key.clone(),
            type_: *type_,
            duration: *duration,
        });
        Ok(true)
    }

    /// Waits until the ticket is granted. Otherwise it is gone afterwards; `false`: for a deadlock.
    fn wait(thd: &mut Thd, me: &Arc<Waiter>, key: &MdlKey, timeout: Duration) -> Result<bool, Reported> {
        let status = Self::timed_wait(thd, me, key.namespace.wait_stage(), timeout);
        // Under the lock of the shard nobody grants it any more.
        let mut shard = LOCKS.shard(key);
        let granted = *me.status.lock() == WaitStatus::Granted;
        *me.waiting_for.lock() = None;
        if granted {
            return Ok(true);
        }
        if let Some(lock) = shard.get_mut(key) {
            lock.waiting.retain(|t| !Arc::ptr_eq(&t.owner, me));
            lock.reschedule_waiters(key);
        }
        drop(shard);
        if status == WaitStatus::Victim {
            return Ok(false);
        }
        Err(Self::not_granted(thd))
    }

    /// Nobody gave the lock: `MDL_wait::KILLED` or `TIMEOUT`.
    fn not_granted(thd: &mut Thd) -> Reported {
        match thd.shared.killed() {
            KilledState::NotKilled => thd.my_error(ER_LOCK_WAIT_TIMEOUT, &[]),
            _ => thd.lock_wait_killed(),
        }
    }

    /// `TABLE_SHARE::wait_for_old_version`: until nobody has the table open. `false`: it is the victim of a deadlock. `key`: of its name.
    pub fn wait_for_old_version(
        thd: &mut Thd,
        key: MdlKey,
        share: &Arc<TableShare>,
        weight: u32,
    ) -> Result<bool, Reported> {
        let me = Self::waiter(thd);
        *me.status.lock() = WaitStatus::Empty;
        *me.waiting_for.lock() = Some(WaitingFor::Flush(key, share.clone(), weight));
        let waker = me.clone();
        let is_used = share.users.add_ticket(me.thread_id, move || {
            let mut status = waker.status.lock();
            if *status == WaitStatus::Empty {
                *status = WaitStatus::Granted;
                waker.cond.notify_one();
            }
        });
        let timeout = Duration::from_secs(thd.variables.lock_wait_timeout);
        let status = match is_used {
            true => Self::timed_wait(thd, &me, stage_waiting_for_table_flush, timeout),
            false => WaitStatus::Granted,
        };
        share.users.remove_ticket(me.thread_id);
        *me.waiting_for.lock() = None;
        match status {
            WaitStatus::Granted => Ok(true),
            WaitStatus::Victim => Ok(false),
            WaitStatus::Empty => {
                thd.check_killed()?;
                Err(Self::not_granted(thd))
            }
        }
    }

    /// `MDL_wait::timed_wait`; `Empty`: the time has run out, or the session was killed.
    fn timed_wait(thd: &mut Thd, me: &Arc<Waiter>, stage: Stage, timeout: Duration) -> WaitStatus {
        Self::find_deadlock(me);
        let stage = thd.enter_stage(stage);
        let waker = me.clone();
        thd.shared.enter_cond(move || {
            let _status = waker.status.lock();
            waker.cond.notify_one();
        });
        let deadline = Instant::now() + timeout;
        let status = {
            let mut status = me.status.lock();
            loop {
                let ended = *status != WaitStatus::Empty || thd.shared.killed() != KilledState::NotKilled;
                if ended || me.cond.wait_until(&mut status, deadline).timed_out() {
                    break;
                }
            }
            *status
        };
        thd.shared.exit_cond();
        thd.enter_stage(stage);
        status
    }

    /// `find_deadlock`: ends the wait of one session on every circle that goes through this one.
    fn find_deadlock(me: &Arc<Waiter>) {
        loop {
            let shards: Vec<MutexGuard<Shard>> = LOCKS.shards.iter().map(|s| s.lock()).collect();
            let Some(victim) = find_victim(&shards, me) else {
                return;
            };
            let mut status = victim.status.lock();
            if *status == WaitStatus::Empty {
                *status = WaitStatus::Victim;
                victim.cond.notify_one();
            }
            if Arc::ptr_eq(&victim, me) {
                return;
            }
        }
    }

    /// `upgrade_shared_lock`: the lock on a name becomes a stronger one.
    pub fn upgrade_shared_lock(thd: &mut Thd, key: &MdlKey, new_type: MdlType) -> Result<(), Reported> {
        let context = thd.slot::<MdlContext>();
        let Some(old) = context.held.iter().find(|h| h.key == *key).cloned() else {
            unreachable!("only a lock that is there is made stronger")
        };
        if Self::covers(key, old.type_, new_type) {
            return Ok(());
        }
        let request = MdlRequest {
            key: key.clone(),
            type_: new_type,
            duration: old.duration,
        };
        Self::acquire_lock(thd, &request)?;
        let mut found = false;
        thd.slot::<MdlContext>().release(|h| {
            let is_old = !found && h.key == *key && h.type_ == old.type_;
            found |= is_old;
            is_old
        });
        Ok(())
    }

    /// Gives back the locks that `which` names, asked in the order in which they were taken.
    fn release(&mut self, mut which: impl FnMut(&Held) -> bool) {
        let Some(me) = &self.waiter else {
            return;
        };
        self.held.retain(|held| {
            if !which(held) {
                return true;
            }
            let mut shard = LOCKS.shard(&held.key);
            if let Some(lock) = shard.get_mut(&held.key) {
                let same = |t: &Ticket| Arc::ptr_eq(&t.owner, me) && t.type_ == held.type_;
                if let Some(i) = lock.granted.iter().position(same) {
                    lock.granted.swap_remove(i);
                }
                lock.reschedule_waiters(&held.key);
                if lock.granted.is_empty() && lock.waiting.is_empty() {
                    shard.remove(&held.key);
                }
            }
            false
        });
    }

    /// `release_statement_locks`
    pub fn release_statement_locks(thd: &mut Thd) {
        thd.slot::<MdlContext>()
            .release(|h| h.duration == MdlDuration::Statement);
    }

    /// `release_transactional_locks`: at the end of a transaction, and of a statement outside of one.
    pub fn release_transactional_locks(thd: &mut Thd) {
        thd.slot::<MdlContext>()
            .release(|h| h.duration != MdlDuration::Explicit);
    }

    /// `mdl_savepoint`: how many locks there are that end with the statement, and with the transaction.
    pub fn mdl_savepoint(thd: &mut Thd) -> (usize, usize) {
        let held = &thd.slot::<MdlContext>().held;
        let count = |duration| held.iter().filter(|h| h.duration == duration).count();
        (count(MdlDuration::Statement), count(MdlDuration::Transaction))
    }

    /// `rollback_to_savepoint`: gives back the locks that came later.
    pub fn rollback_to_savepoint(thd: &mut Thd, savepoint: (usize, usize)) {
        let (mut statement, mut transaction) = savepoint;
        thd.slot::<MdlContext>().release(|h| {
            let left = match h.duration {
                MdlDuration::Statement => &mut statement,
                MdlDuration::Transaction => &mut transaction,
                MdlDuration::Explicit => return false,
            };
            let is_older = *left > 0;
            *left -= usize::from(is_older);
            !is_older
        });
    }

    /// `release_lock` of an explicit lock; one of them, if there are more.
    pub fn release_explicit_lock(thd: &mut Thd, key: &MdlKey) -> bool {
        let mut found = false;
        thd.slot::<MdlContext>().release(|h| {
            let is_it = !found && h.duration == MdlDuration::Explicit && h.key == *key;
            found |= is_it;
            is_it
        });
        found
    }
}

/// What `performance_schema.metadata_locks` shows: the key, the type, whether it is granted, the thread, and how long it lasts.
pub fn metadata_locks() -> Vec<(MdlKey, MdlType, bool, u32, MdlDuration)> {
    let mut found = Vec::new();
    for shard in &LOCKS.shards {
        for (key, lock) in shard.lock().iter() {
            let lists = [(&lock.granted, true), (&lock.waiting, false)];
            for (list, granted) in lists {
                found.extend(
                    list.iter()
                        .map(|t| (key.clone(), t.type_, granted, t.owner.thread_id, t.duration)),
                );
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    fn table(name: &str, type_: MdlType) -> MdlRequest {
        MdlRequest::new(Namespace::Table, "d", name, type_, MdlDuration::Transaction)
    }

    /// Runs `f` in a session of its own once the first `n` tickets wait.
    fn when_waiting(n: usize, prefix: &str) {
        let waiting = || {
            metadata_locks()
                .iter()
                .filter(|l| !l.2 && l.0.name.starts_with(prefix))
                .count()
        };
        while waiting() < n {
            thread::sleep(Duration::from_millis(1));
        }
    }

    /// The groups of unittest/gunit/mdl-t.cc: compatible types, waiting, upgrades, deadlocks, kills.
    #[test]
    fn locks_wait_for_each_other() {
        let (mut a, mut b) = (Thd::new(1), Thd::new(2));
        let mut both = |x: MdlType, y: MdlType| {
            MdlContext::acquire_lock(&mut a, &table("t", x)).unwrap();
            let got = MdlContext::try_acquire_lock(&mut b, &table("t", y)).unwrap();
            MdlContext::release_transactional_locks(&mut a);
            MdlContext::release_transactional_locks(&mut b);
            got
        };
        for (x, y, together) in [
            (SR, SW, true),
            (SW, SW, true),
            (SR, X, false),
            (S, SNRW, true),
            (SR, SNRW, false),
            (SU, SW, true),
            (SU, SU, false),
            (SNW, SR, true),
            (SNW, SW, false),
            (SRO, SW, false),
            (X, MdlType::SharedHighPrio, false),
        ] {
            assert_eq!((both(x, y), both(y, x)), (together, together), "{x:?} {y:?}");
        }

        // An exclusive lock waits for the reader, and readers that come later wait behind it.
        MdlContext::acquire_lock(&mut a, &table("w", SR)).unwrap();
        let writer = thread::spawn(|| {
            let mut c = Thd::new(3);
            MdlContext::acquire_lock(&mut c, &table("w", X)).is_ok()
        });
        when_waiting(1, "w");
        assert!(!MdlContext::try_acquire_lock(&mut b, &table("w", SR)).unwrap());
        assert!(MdlContext::try_acquire_lock(&mut b, &table("w", MdlType::SharedHighPrio)).unwrap());
        // Who has the lock gets it again, for as long as it likes.
        let own = MdlRequest {
            duration: MdlDuration::Explicit,
            ..table("w", S)
        };
        assert!(MdlContext::try_acquire_lock(&mut a, &own).unwrap());
        assert!(MdlContext::release_explicit_lock(&mut a, &own.key));
        MdlContext::release_transactional_locks(&mut a);
        MdlContext::release_transactional_locks(&mut b);
        assert!(writer.join().unwrap());

        // Of two that wait for each other the one with the weaker lock gives up.
        MdlContext::acquire_lock(&mut a, &table("y1", SR)).unwrap();
        let ddl = thread::spawn(|| {
            let mut c = Thd::new(4);
            MdlContext::acquire_lock(&mut c, &table("y2", X)).unwrap();
            MdlContext::acquire_lock(&mut c, &table("y1", X)).is_ok()
        });
        when_waiting(1, "y");
        assert!(MdlContext::acquire_lock(&mut a, &table("y2", SR)).is_err());
        assert_eq!(a.da().error().unwrap().mysql_errno, ER_LOCK_DEADLOCK);
        MdlContext::release_transactional_locks(&mut a);
        assert!(ddl.join().unwrap());

        // Time runs out; a kill ends the wait.
        MdlContext::acquire_lock(&mut a, &table("z", X)).unwrap();
        b.variables.lock_wait_timeout = 1;
        assert!(MdlContext::acquire_lock(&mut b, &table("z", S)).is_err());
        assert_eq!(b.da().error().unwrap().mysql_errno, ER_LOCK_WAIT_TIMEOUT);
        let shared = Arc::new(session::ThdShared::new(5));
        let own = shared.clone();
        let killed = thread::spawn(move || {
            let mut c = Thd::from_shared(own);
            let failed = MdlContext::acquire_lock(&mut c, &table("z", S)).is_err();
            (failed, c.da().error().unwrap().mysql_errno)
        });
        when_waiting(1, "z");
        shared.awake(KilledState::KillQuery);
        assert_eq!(killed.join().unwrap(), (true, errors::ER_QUERY_INTERRUPTED));

        // The same lock twice, and a stronger one in its place.
        MdlContext::release_transactional_locks(&mut a);
        MdlContext::acquire_lock(&mut a, &table("u", SU)).unwrap();
        MdlContext::acquire_lock(&mut a, &table("u", SR)).unwrap();
        MdlContext::upgrade_shared_lock(&mut a, &table("u", X).key, X).unwrap();
        assert!(MdlContext::owns_lock(&mut a, &table("u", X).key, SW));
        assert!(!MdlContext::try_acquire_lock(&mut b, &table("u", S)).unwrap());
        drop(a);
        assert!(MdlContext::try_acquire_lock(&mut b, &table("u", X)).unwrap());
        drop(b);
        assert!(metadata_locks().is_empty());
    }
}
