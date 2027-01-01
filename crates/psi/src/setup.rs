// Copyright (c) 2008, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/perfschema/pfs_setup_actor.cc, pfs_setup_object.cc, table_setup_consumers.cc, pfs_instr_class.cc
// (setup_objects_version).

//! What is to be measured: the consumers, for whom (`setup_actors`) and of what (`setup_objects`). It stays until the server stops.

use parking_lot::RwLock;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering::Relaxed};

macro_rules! consumers {
    ($($id:ident = $name:literal: $default:literal),* $(,)?) => {
        /// The consumers, in the order of `setup_consumers`
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum Consumer {
            $($id),*
        }

        pub const CONSUMERS: &[(Consumer, &str)] = &[$((Consumer::$id, $name)),*];
        static FLAGS: [AtomicBool; CONSUMERS.len()] = [$(AtomicBool::new($default)),*];
    };
}

consumers! {
    EventsStagesCurrent = "events_stages_current": false,
    EventsStagesHistory = "events_stages_history": false,
    EventsStagesHistoryLong = "events_stages_history_long": false,
    EventsStatementsCpu = "events_statements_cpu": false,
    EventsStatementsCurrent = "events_statements_current": true,
    EventsStatementsHistory = "events_statements_history": true,
    EventsStatementsHistoryLong = "events_statements_history_long": false,
    EventsTransactionsCurrent = "events_transactions_current": true,
    EventsTransactionsHistory = "events_transactions_history": true,
    EventsTransactionsHistoryLong = "events_transactions_history_long": false,
    EventsWaitsCurrent = "events_waits_current": false,
    EventsWaitsHistory = "events_waits_history": false,
    EventsWaitsHistoryLong = "events_waits_history_long": false,
    GlobalInstrumentation = "global_instrumentation": true,
    ThreadInstrumentation = "thread_instrumentation": true,
    StatementsDigest = "statements_digest": true,
}

impl Consumer {
    #[inline]
    pub fn is_on(self) -> bool {
        FLAGS[self as usize].load(Relaxed)
    }
    pub fn set(self, on: bool) {
        FLAGS[self as usize].store(on, Relaxed);
    }
}

/// The largest sizes of the tables, and the number of rows that found no place.
pub static SETUP_ACTORS_SIZE: AtomicUsize = AtomicUsize::new(usize::MAX);
pub static SETUP_OBJECTS_SIZE: AtomicUsize = AtomicUsize::new(usize::MAX);

/// Why a row of a setup table was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetupError {
    /// `HA_ERR_FOUND_DUPP_KEY`
    Duplicate,
    /// `HA_ERR_RECORD_FILE_FULL`
    Full,
    /// `HA_ERR_RECORD_DELETED`
    Deleted,
}

/// `PFS_setup_actor`
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetupActor {
    pub host: Vec<u8>,
    pub user: Vec<u8>,
    pub role: Vec<u8>,
    pub enabled: bool,
    pub history: bool,
}

/// `PFS_setup_object`
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetupObject {
    /// `EVENT`, `FUNCTION`, `PROCEDURE`, `TABLE` or `TRIGGER`
    pub object_type: &'static str,
    pub schema: Vec<u8>,
    pub name: Vec<u8>,
    pub enabled: bool,
    pub timed: bool,
}

/// `OBJECT_TYPE` of `setup_objects`
pub const OBJECT_TYPES: [&str; 5] = ["EVENT", "FUNCTION", "PROCEDURE", "TABLE", "TRIGGER"];

trait Row: Clone {
    fn is_same(&self, other: &Self) -> bool;
}

impl Row for SetupActor {
    fn is_same(&self, other: &Self) -> bool {
        (&self.host, &self.user, &self.role) == (&other.host, &other.user, &other.role)
    }
}

impl Row for SetupObject {
    fn is_same(&self, other: &Self) -> bool {
        let same = |a: &[u8], b: &[u8]| a.eq_ignore_ascii_case(b);
        self.object_type == other.object_type && same(&self.schema, &other.schema) && same(&self.name, &other.name)
    }
}

/// A table that is written to
pub struct Setup<T> {
    rows: RwLock<Option<Vec<T>>>,
    defaults: fn() -> Vec<T>,
    size: &'static AtomicUsize,
}

static OBJECTS_VERSION: AtomicU32 = AtomicU32::new(0);

/// It changes when `setup_objects` does: who keeps what was found there looks again.
pub fn setup_objects_version() -> u32 {
    OBJECTS_VERSION.load(Relaxed)
}

pub static ACTORS: Setup<SetupActor> = Setup {
    rows: RwLock::new(None),
    defaults: || {
        let any = || b"%".to_vec();
        vec![SetupActor {
            host: any(),
            user: any(),
            role: any(),
            enabled: true,
            history: true,
        }]
    },
    size: &SETUP_ACTORS_SIZE,
};

/// `install_default_setup`
pub static OBJECTS: Setup<SetupObject> = Setup {
    rows: RwLock::new(None),
    defaults: || {
        let schemas = ["mysql", "performance_schema", "information_schema", "%"];
        let all = OBJECT_TYPES
            .iter()
            .flat_map(|object_type| schemas.map(|s| (*object_type, s)));
        all.map(|(object_type, schema)| SetupObject {
            object_type,
            schema: schema.into(),
            name: b"%".to_vec(),
            enabled: schema == "%",
            timed: schema == "%",
        })
        .collect()
    },
    size: &SETUP_OBJECTS_SIZE,
};

#[expect(private_bounds, reason = "only the two tables above are made of it")]
impl<T: Row> Setup<T> {
    fn write<R>(&self, change: impl FnOnce(&mut Vec<T>, usize) -> R) -> R {
        let size = self.size.load(Relaxed);
        let mut rows = self.rows.write();
        let rows = rows.get_or_insert_with(|| {
            let mut rows = (self.defaults)();
            rows.truncate(size);
            rows
        });
        OBJECTS_VERSION.fetch_add(1, Relaxed);
        change(rows, size)
    }

    pub fn rows(&self) -> Vec<T> {
        self.read(Vec::clone)
    }

    fn read<R>(&self, look: impl FnOnce(&Vec<T>) -> R) -> R {
        loop {
            if let Some(rows) = self.rows.read().as_ref() {
                return look(rows);
            }
            self.write(|_, _| ());
        }
    }

    pub fn insert(&self, row: T) -> Result<(), SetupError> {
        self.write(|rows, size| {
            if rows.iter().any(|r| r.is_same(&row)) {
                return Err(SetupError::Duplicate);
            }
            if rows.len() >= size {
                return Err(SetupError::Full);
            }
            rows.push(row);
            Ok(())
        })
    }

    /// Puts a row in the place of the one with its key.
    pub fn update(&self, row: T) -> Result<(), SetupError> {
        self.write(|rows, _| {
            let place = rows.iter_mut().find(|r| r.is_same(&row));
            *place.ok_or(SetupError::Deleted)? = row;
            Ok(())
        })
    }

    pub fn delete(&self, row: &T) -> Result<(), SetupError> {
        self.write(|rows, _| {
            let place = rows.iter().position(|r| r.is_same(row));
            rows.remove(place.ok_or(SetupError::Deleted)?);
            Ok(())
        })
    }

    pub fn truncate(&self) {
        self.write(|rows, _| rows.clear());
    }
}

/// `lookup_setup_actor`: whether the sessions of an account are measured, and keep their history.
pub fn lookup_setup_actor(user: &[u8], host: &[u8]) -> (bool, bool) {
    ACTORS.read(|rows| {
        let keys: [(&[u8], &[u8]); 4] = [(user, host), (user, b"%"), (b"%", host), (b"%", b"%")];
        let of = |(user, host): (&[u8], &[u8])| {
            let mut rows = rows.iter();
            rows.find(|r| r.user == user && r.host == host && r.role == b"%")
        };
        keys.into_iter()
            .find_map(of)
            .map_or((false, false), |r| (r.enabled, r.history))
    })
}

/// `lookup_setup_object`: whether an object is measured, and with its times.
pub fn lookup_setup_object(object_type: &str, schema: &[u8], name: &[u8]) -> (bool, bool) {
    OBJECTS.read(|rows| {
        let keys: [(&[u8], &[u8]); 3] = [(schema, name), (schema, b"%"), (b"%", b"%")];
        let of = |(schema, name): (&[u8], &[u8])| {
            let mut rows = rows.iter().filter(|r| r.object_type == object_type);
            rows.find(|r| r.schema.eq_ignore_ascii_case(schema) && r.name.eq_ignore_ascii_case(name))
        };
        keys.into_iter()
            .find_map(of)
            .map_or((false, false), |r| (r.enabled, r.timed))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_nearest_row_counts() {
        assert_eq!(lookup_setup_object("TABLE", b"test", b"t1"), (true, true));
        assert_eq!(lookup_setup_object("TABLE", b"mysql", b"user"), (false, false));
        let row = |schema: &str, name: &str, timed| SetupObject {
            object_type: "TABLE",
            schema: schema.into(),
            name: name.into(),
            enabled: true,
            timed,
        };
        OBJECTS.insert(row("test", "%", false)).expect("a new row");
        OBJECTS.insert(row("test", "T1", true)).expect("a new row");
        assert_eq!(OBJECTS.insert(row("test", "%", true)), Err(SetupError::Duplicate));
        assert_eq!(lookup_setup_object("TABLE", b"test", b"t1"), (true, true));
        assert_eq!(lookup_setup_object("TABLE", b"test", b"t2"), (true, false));
        let any = ACTORS.rows().remove(0);
        assert_eq!(lookup_setup_actor(b"u", b"h"), (true, true));
        ACTORS
            .update(SetupActor {
                history: false,
                ..any.clone()
            })
            .expect("the row is there");
        ACTORS
            .insert(SetupActor {
                user: b"u".to_vec(),
                ..any.clone()
            })
            .expect("a new row");
        assert_eq!(lookup_setup_actor(b"u", b"h"), (true, true));
        assert_eq!(lookup_setup_actor(b"v", b"h"), (true, false));
        ACTORS.truncate();
        assert_eq!(lookup_setup_actor(b"u", b"h"), (false, false));
    }
}
