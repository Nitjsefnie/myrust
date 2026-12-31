// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_class.h, sql/sql_class.cc.

use crate::sql_error::*;
use crate::system_variables::SystemVariables;
use errors::Arg;
use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

/// `THD::killed_state`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum KilledState {
    NotKilled = 0,
    KillConnection = 1,
    KillQuery = 2,
    KillTimeout = 3,
}

/// What other threads see of a session.
#[derive(Debug, Default)]
pub struct ThdShared {
    pub thread_id: u32,
    killed: AtomicU8,
}

impl ThdShared {
    pub fn new(thread_id: u32) -> ThdShared {
        ThdShared {
            thread_id,
            ..Default::default()
        }
    }

    pub fn killed(&self) -> KilledState {
        match self.killed.load(Ordering::Relaxed) {
            0 => KilledState::NotKilled,
            1 => KilledState::KillConnection,
            2 => KilledState::KillQuery,
            _ => KilledState::KillTimeout,
        }
    }

    pub fn set_killed(&self, state: KilledState) {
        self.killed.store(state as u8, Ordering::Relaxed);
    }
}

/// `Internal_error_handler`: sees a condition before the diagnostics area does, may change its severity, and swallows it by returning `true`.
pub trait InternalErrorHandler {
    fn handle_condition(&mut self, condition: &mut SqlCondition) -> bool;
    fn as_any(self: Box<Self>) -> Box<dyn Any>;
}

/// A part of a session that belongs to a higher crate (open tables, transaction, prepared statements), found by its type.
pub trait Slot: Any + Default {}

/// `THD`
pub struct Thd {
    pub variables: SystemVariables,
    pub shared: Arc<ThdShared>,
    /// The last one is the current one: a handler of a stored program works in one of its own.
    da: Vec<DiagnosticsArea>,
    handlers: Vec<Box<dyn InternalErrorHandler>>,
    slots: HashMap<TypeId, Box<dyn Any>>,
    /// `lc_messages`, as the short name of `errors::LANGUAGES`.
    pub message_language: &'static str,
}

impl Thd {
    pub fn new(thread_id: u32) -> Thd {
        Thd {
            variables: SystemVariables::default(),
            shared: Arc::new(ThdShared::new(thread_id)),
            da: vec![DiagnosticsArea::default()],
            handlers: Vec::new(),
            slots: HashMap::new(),
            message_language: "eng",
        }
    }

    /// `get_stmt_da`
    pub fn da(&mut self) -> &mut DiagnosticsArea {
        self.da.last_mut().expect("a session has a diagnostics area")
    }

    pub fn push_diagnostics_area(&mut self, da: DiagnosticsArea) {
        self.da.push(da);
    }

    pub fn pop_diagnostics_area(&mut self) -> DiagnosticsArea {
        assert!(self.da.len() > 1);
        self.da.pop().expect("checked")
    }

    pub fn push_internal_handler(&mut self, handler: Box<dyn InternalErrorHandler>) {
        self.handlers.push(handler);
    }

    pub fn pop_internal_handler(&mut self) -> Box<dyn InternalErrorHandler> {
        self.handlers.pop().expect("a handler was pushed")
    }

    /// `my_error`: the statement fails with this error.
    pub fn my_error(&mut self, code: u32, args: &[Arg]) -> Reported {
        let text = errors::format(errors::text_in(code, self.message_language), args);
        self.my_message(code, text)
    }

    /// `my_message`: as `my_error`, with a text of its own.
    pub fn my_message(&mut self, code: u32, text: Vec<u8>) -> Reported {
        self.raise(SqlCondition::new(code, Severity::Error, text));
        Reported(())
    }

    /// `push_warning_printf` with the message of the error itself.
    pub fn push_warning(&mut self, severity: Severity, code: u32, args: &[Arg]) {
        let text = errors::format(errors::text_in(code, self.message_language), args);
        self.raise(SqlCondition::new(code, severity, text));
    }

    /// `THD::raise_condition`
    pub fn raise(&mut self, mut condition: SqlCondition) {
        for handler in self.handlers.iter_mut().rev() {
            if handler.handle_condition(&mut condition) {
                return;
            }
        }
        let max = self.variables.max_error_count;
        let da = self.da();
        if condition.severity == Severity::Error && !da.is_error() {
            da.status = DiagnosticsStatus::Error(Box::new(condition.clone()));
        }
        da.push(condition, max);
    }

    /// `Err` once the session or its statement is killed: asked for in every loop that can be long.
    pub fn check_killed(&mut self) -> Result<(), Reported> {
        match self.shared.killed() {
            KilledState::NotKilled => Ok(()),
            KilledState::KillConnection => Err(self.my_error(errors::ER_SERVER_SHUTDOWN, &[])),
            KilledState::KillQuery => Err(self.my_error(errors::ER_QUERY_INTERRUPTED, &[])),
            KilledState::KillTimeout => Err(self.my_error(errors::ER_QUERY_TIMEOUT, &[])),
        }
    }

    /// A higher crate's part of the session, made on first use.
    pub fn slot<T: Slot>(&mut self) -> &mut T {
        self.slots
            .entry(TypeId::of::<T>())
            .or_insert_with(|| Box::new(T::default()))
            .downcast_mut()
            .expect("a slot is stored under its type")
    }

    /// Takes the part out, to use it beside `&mut Thd`; `put_slot` brings it back.
    pub fn take_slot<T: Slot>(&mut self) -> T {
        self.slots
            .remove(&TypeId::of::<T>())
            .and_then(|b| b.downcast().ok())
            .map_or_else(T::default, |b| *b)
    }

    pub fn put_slot<T: Slot>(&mut self, value: T) {
        self.slots.insert(TypeId::of::<T>(), Box::new(value));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_error_is_the_statements() {
        let mut thd = Thd::new(1);
        thd.push_warning(Severity::Warning, errors::ER_BAD_DB_ERROR, &["a".into()]);
        assert!(!thd.da().is_error());
        let _ = thd.my_error(errors::ER_NO_SUCH_TABLE, &["d".into(), "t".into()]);
        let _ = thd.my_error(errors::ER_BAD_DB_ERROR, &["b".into()]);
        let da = thd.da();
        let e = da.error().unwrap();
        assert_eq!(
            (e.mysql_errno, &e.sqlstate, e.message_text.as_slice()),
            (1146, b"42S02", &b"Table 'd.t' doesn't exist"[..])
        );
        assert_eq!((da.conditions.len(), da.error_count(), da.warn_count()), (3, 2, 3));
    }
}
