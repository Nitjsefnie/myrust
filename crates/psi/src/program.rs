// Copyright (c) 2008, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/perfschema/pfs_program.cc, pfs_prepared_stmt.cc.

//! The stored programs and the prepared statements that were used, with their sums.

use crate::events::{ObjectName, StatementLocker};
use crate::stat::{SingleStat, StatementStat};
use crate::{Consumer, current_thread, lookup_setup_object, timer};
use parking_lot::Mutex;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};

/// `PFS_program`
#[derive(Debug)]
pub struct Program {
    pub name: ObjectName,
    /// The program itself, and the statements in it
    pub stat: Mutex<(SingleStat, StatementStat)>,
}

static PROGRAMS: Mutex<BTreeMap<ObjectName, Arc<Program>>> = Mutex::new(BTreeMap::new());
/// `performance_schema_max_program_instances`, `performance_schema_max_prepared_statements_instances`
pub static MAX_PROGRAMS: AtomicUsize = AtomicUsize::new(usize::MAX);
pub static MAX_PREPARED_STMTS: AtomicUsize = AtomicUsize::new(usize::MAX);
pub static PROGRAM_LOST: AtomicU64 = AtomicU64::new(0);
pub static PREPARED_STMT_LOST: AtomicU64 = AtomicU64::new(0);

/// `get_sp_share`, `find_or_create_program`. `object_type`: `EVENT`, `FUNCTION`, `PROCEDURE` or `TRIGGER`
pub fn find_or_create_program(object_type: &'static str, schema: &[u8], name: &[u8]) -> Option<Arc<Program>> {
    if !Consumer::GlobalInstrumentation.is_on() {
        return None;
    }
    let name = ObjectName {
        object_type,
        schema: schema.to_vec(),
        name: name.to_vec(),
    };
    let mut programs = PROGRAMS.lock();
    if let Some(program) = programs.get(&name) {
        return Some(program.clone());
    }
    if programs.len() >= MAX_PROGRAMS.load(Relaxed) {
        PROGRAM_LOST.fetch_add(1, Relaxed);
        return None;
    }
    let program = Arc::new(Program {
        name: name.clone(),
        stat: Mutex::default(),
    });
    programs.insert(name, program.clone());
    Some(program)
}

/// `drop_program`
pub fn drop_program(object_type: &'static str, schema: &[u8], name: &[u8]) {
    PROGRAMS.lock().remove(&ObjectName {
        object_type,
        schema: schema.to_vec(),
        name: name.to_vec(),
    });
}

pub fn programs() -> Vec<Arc<Program>> {
    PROGRAMS.lock().values().cloned().collect()
}

/// `start_sp`, `end_sp`: runs a program and counts it, if `setup_objects` says so.
pub fn run_program<R>(program: Option<&Arc<Program>>, body: impl FnOnce() -> R) -> R {
    let is_measured = |program: &&Arc<Program>| {
        let name = &program.name;
        let (enabled, timed) = lookup_setup_object(name.object_type, &name.schema, &name.name);
        let thread_is = !Consumer::ThreadInstrumentation.is_on() || current_thread().is_some_and(|t| t.is_enabled());
        (enabled && thread_is && Consumer::GlobalInstrumentation.is_on()).then_some(timed)
    };
    let Some((program, timed)) = program.and_then(|p| Some((p, is_measured(&p)?))) else {
        return body();
    };
    let start = timed.then(timer);
    let result = body();
    program.stat.lock().0.add(1, start.map(|start| timer() - start));
    result
}

/// The sums of a prepared statement
#[derive(Clone, Copy, Debug, Default)]
pub struct PreparedStat {
    pub prepare: SingleStat,
    pub reprepare: SingleStat,
    pub execute: StatementStat,
}

/// `PFS_prepared_stmt`
#[derive(Debug)]
pub struct PreparedStmt {
    pub instance: u64,
    pub statement_id: u64,
    pub statement_name: Option<Vec<u8>>,
    pub sql_text: Vec<u8>,
    pub owner_thread_id: u64,
    pub owner_event_id: u64,
    pub owner: Option<ObjectName>,
    pub stat: Mutex<PreparedStat>,
}

static PREPARED_STMTS: Mutex<BTreeMap<u64, Arc<PreparedStmt>>> = Mutex::new(BTreeMap::new());
static NEXT_INSTANCE: AtomicU64 = AtomicU64::new(1);

/// `create_prepared_stmt`: the statement that `locker` stands for makes it.
pub fn create_prepared_stmt(
    locker: Option<&mut StatementLocker>,
    statement_id: u64,
    statement_name: Option<&[u8]>,
    sql_text: &[u8],
) -> Option<Arc<PreparedStmt>> {
    let locker = locker?;
    let thread = current_thread()?;
    let mut all = PREPARED_STMTS.lock();
    if all.len() >= MAX_PREPARED_STMTS.load(Relaxed) {
        PREPARED_STMT_LOST.fetch_add(1, Relaxed);
        return None;
    }
    let max = crate::MAX_SQL_TEXT.load(Relaxed);
    let stmt = Arc::new(PreparedStmt {
        instance: NEXT_INSTANCE.fetch_add(1, Relaxed),
        statement_id,
        statement_name: statement_name.map(<[u8]>::to_vec),
        sql_text: sql_text[..sql_text.len().min(max)].to_vec(),
        owner_thread_id: thread.thread_internal_id,
        owner_event_id: locker.event_id().unwrap_or(0),
        owner: locker.program_name(),
        stat: Mutex::default(),
    });
    all.insert(stmt.instance, stmt.clone());
    drop(all);
    locker.set_prepared(stmt.clone(), false);
    Some(stmt)
}

impl PreparedStmt {
    /// `destroy_prepared_stmt`
    pub fn destroy(&self) {
        PREPARED_STMTS.lock().remove(&self.instance);
    }
    /// `reprepare_prepared_stmt`
    pub fn count_reprepare(&self) {
        self.stat.lock().reprepare.add(1, None);
    }
}

pub fn prepared_stmts() -> Vec<Arc<PreparedStmt>> {
    PREPARED_STMTS.lock().values().cloned().collect()
}
