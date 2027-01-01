// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/lock.cc (Global_read_lock), sql/sql_backup_lock.cc.

//! `FLUSH TABLES WITH READ LOCK` and `LOCK INSTANCE FOR BACKUP`: locks on names that nobody else has to know of. What changes tables asks for
//! an intention lock on `Namespace::Global`, what commits for one on `Namespace::Commit`, and DDL for one on `Namespace::BackupLock`.

use crate::mdl::{MdlContext, MdlDuration, MdlRequest, MdlType, Namespace};
use errors::{ER_CANT_UPDATE_WITH_READLOCK, ER_SPECIFIC_ACCESS_DENIED_ERROR};
use session::{Reported, Slot, Thd};

/// `Global_read_lock::m_state`, and whether the session has the instance
#[derive(Default)]
struct GlobalLocks {
    read_lock: bool,
    backup_lock: bool,
}

impl Slot for GlobalLocks {}

fn request(namespace: Namespace) -> MdlRequest {
    MdlRequest::new(namespace, "", "", MdlType::Shared, MdlDuration::Explicit)
}

/// `lock_global_read_lock`, `make_global_read_lock_block_commit`; `close` is done between the two.
pub fn lock_global_read_lock(
    thd: &mut Thd,
    close: impl FnOnce(&mut Thd) -> Result<(), Reported>,
) -> Result<(), Reported> {
    if thd.slot::<GlobalLocks>().read_lock {
        return close(thd);
    }
    let (global, commit) = (request(Namespace::Global), request(Namespace::Commit));
    MdlContext::acquire_lock(thd, &global)?;
    let closed = close(thd);
    if let Err(reported) = MdlContext::acquire_lock(thd, &commit) {
        MdlContext::release_explicit_lock(thd, &global.key);
        return Err(reported);
    }
    // The lock is there also when the tables could not be closed.
    thd.slot::<GlobalLocks>().read_lock = true;
    closed
}

/// `unlock_global_read_lock`
pub fn unlock_global_read_lock(thd: &mut Thd) {
    if std::mem::take(&mut thd.slot::<GlobalLocks>().read_lock) {
        MdlContext::release_explicit_lock(thd, &request(Namespace::Commit).key);
        MdlContext::release_explicit_lock(thd, &request(Namespace::Global).key);
    }
}

/// `Global_read_lock::is_acquired`
pub fn is_acquired(thd: &mut Thd) -> bool {
    thd.slot::<GlobalLocks>().read_lock
}

/// `can_acquire_protection`: who has the lock changes nothing either.
pub fn can_acquire_protection(thd: &mut Thd) -> Result<(), Reported> {
    match is_acquired(thd) {
        true => Err(thd.my_error(ER_CANT_UPDATE_WITH_READLOCK, &[])),
        false => Ok(()),
    }
}

/// The lock of who changes tables, for the statement.
pub fn acquire_protection(thd: &mut Thd) -> Result<(), Reported> {
    if thd.ignore_global_read_lock {
        return Ok(());
    }
    can_acquire_protection(thd)?;
    let (ix, statement) = (MdlType::IntentionExclusive, MdlDuration::Statement);
    MdlContext::acquire_lock(thd, &MdlRequest::new(Namespace::Global, "", "", ix, statement))
}

fn check_backup_admin(thd: &mut Thd) -> Result<(), Reported> {
    if thd.security_ctx.skip_grants || thd.security_ctx.has_global_grant("BACKUP_ADMIN") {
        return Ok(());
    }
    Err(thd.my_error(ER_SPECIFIC_ACCESS_DENIED_ERROR, &["BACKUP_ADMIN".into()]))
}

/// LOCK INSTANCE FOR BACKUP
pub fn lock_instance(thd: &mut Thd) -> Result<(), Reported> {
    check_backup_admin(thd)?;
    if !thd.slot::<GlobalLocks>().backup_lock {
        MdlContext::acquire_lock(thd, &request(Namespace::BackupLock))?;
        thd.slot::<GlobalLocks>().backup_lock = true;
    }
    thd.my_ok(0, 0, b"");
    Ok(())
}

/// UNLOCK INSTANCE
pub fn unlock_instance(thd: &mut Thd) -> Result<(), Reported> {
    check_backup_admin(thd)?;
    if std::mem::take(&mut thd.slot::<GlobalLocks>().backup_lock) {
        MdlContext::release_explicit_lock(thd, &request(Namespace::BackupLock).key);
    }
    thd.my_ok(0, 0, b"");
    Ok(())
}
