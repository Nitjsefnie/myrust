// Copyright (c) 2008, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/perfschema/table_setup_{actors,consumers,instruments,objects}.cc, pfs_setup_object.cc (the defaults),
// pfs_setup_actor.cc.

//! The `setup_…` tables: what is to be measured. They keep what is written to them until the server stops.

use crate::{Row, StateTable, Texts, Value, register, text};
use errors::HaError;
use handler::HaResult;
use parking_lot::Mutex;
use session::{GLOBAL, Reported, Thd, stages};

type Rows = Result<Vec<Row>, Reported>;

pub fn init() {
    register(
        "setup_consumers",
        StateTable {
            change: Some(|_, old, new| change(&CONSUMERS, 1, old, new)),
            ..StateTable::readonly(|_| Ok(rows(&CONSUMERS, default_consumers)))
        },
    );
    register(
        "setup_actors",
        StateTable {
            truncate: Some(|_| truncate(&ACTORS)),
            change: Some(|_, old, new| change(&ACTORS, 3, old, new)),
            ..StateTable::readonly(|_| Ok(rows(&ACTORS, default_actors)))
        },
    );
    register(
        "setup_objects",
        StateTable {
            truncate: Some(|_| truncate(&OBJECTS)),
            change: Some(|_, old, new| change(&OBJECTS, 3, old, new)),
            ..StateTable::readonly(|_| Ok(rows(&OBJECTS, default_objects)))
        },
    );
    register("setup_instruments", StateTable::readonly(setup_instruments));
}

/// The rows of a table that is written to, as the texts of their columns; `None` until somebody asks for them.
type Setup = Mutex<Option<Vec<Texts>>>;

static CONSUMERS: Setup = Mutex::new(None);
static ACTORS: Setup = Mutex::new(None);
static OBJECTS: Setup = Mutex::new(None);

fn texts(columns: &[&str]) -> Texts {
    columns.iter().map(|c| Some(c.as_bytes().to_vec())).collect()
}

fn yes_or_no(on: bool) -> &'static str {
    if on { "YES" } else { "NO" }
}

fn rows(setup: &Setup, defaults: fn() -> Vec<Texts>) -> Vec<Row> {
    let mut setup = setup.lock();
    let rows = setup.get_or_insert_with(defaults).iter();
    rows.map(|row| row.iter().map(|v| v.as_ref().map_or(Value::Null, text)).collect())
        .collect()
}

fn truncate(setup: &Setup) -> Result<(), Reported> {
    *setup.lock() = Some(Vec::new());
    Ok(())
}

/// The first `keys` columns say which row it is, and stay.
fn change(setup: &Setup, keys: usize, old: Option<&Texts>, new: Option<&Texts>) -> HaResult<()> {
    let mut setup = setup.lock();
    let rows = setup.as_mut().ok_or(HaError::RECORD_DELETED)?;
    let same = |a: &Texts, b: &Texts| a[..keys] == b[..keys];
    let place = old.map(|old| {
        rows.iter()
            .position(|row| same(row, old))
            .ok_or(HaError::RECORD_DELETED)
    });
    match (place.transpose()?, new) {
        (Some(place), Some(new)) => {
            if !same(&rows[place], new) {
                return Err(HaError::WRONG_COMMAND);
            }
            rows[place] = new.clone();
        }
        (Some(place), None) => drop(rows.remove(place)),
        (None, Some(new)) => {
            if rows.iter().any(|row| same(row, new)) {
                return Err(HaError::FOUND_DUPP_KEY);
            }
            rows.push(new.clone());
        }
        (None, None) => {}
    }
    Ok(())
}

fn default_consumers() -> Vec<Texts> {
    macro_rules! consumers {
        ($($name:ident: $option:ident),* $(,)?) => {
            vec![$((stringify!($name), GLOBAL.$option.get())),*]
        };
    }
    let all = consumers! {
        events_stages_current: performance_schema_consumer_events_stages_current,
        events_stages_history: performance_schema_consumer_events_stages_history,
        events_stages_history_long: performance_schema_consumer_events_stages_history_long,
        events_statements_cpu: performance_schema_consumer_events_statements_cpu,
        events_statements_current: performance_schema_consumer_events_statements_current,
        events_statements_history: performance_schema_consumer_events_statements_history,
        events_statements_history_long: performance_schema_consumer_events_statements_history_long,
        events_transactions_current: performance_schema_consumer_events_transactions_current,
        events_transactions_history: performance_schema_consumer_events_transactions_history,
        events_transactions_history_long: performance_schema_consumer_events_transactions_history_long,
        events_waits_current: performance_schema_consumer_events_waits_current,
        events_waits_history: performance_schema_consumer_events_waits_history,
        events_waits_history_long: performance_schema_consumer_events_waits_history_long,
        global_instrumentation: performance_schema_consumer_global_instrumentation,
        thread_instrumentation: performance_schema_consumer_thread_instrumentation,
        statements_digest: performance_schema_consumer_statements_digest,
    };
    all.into_iter()
        .map(|(name, on)| texts(&[name, yes_or_no(on)]))
        .collect()
}

fn default_actors() -> Vec<Texts> {
    vec![texts(&["%", "%", "%", "YES", "YES"])]
}

/// `install_default_setup`
fn default_objects() -> Vec<Texts> {
    let mut all = Vec::new();
    for kind in ["EVENT", "FUNCTION", "PROCEDURE", "TABLE", "TRIGGER"] {
        for schema in ["mysql", "performance_schema", "information_schema", "%"] {
            let on = yes_or_no(schema == "%");
            all.push(texts(&[kind, schema, "%", on, on]));
        }
    }
    all
}

/// Only what is instrumented yet: the stages.
fn setup_instruments(_: &mut Thd) -> Rows {
    // `PSI_FLAG_STAGE_PROGRESS`, which is on by itself
    let row = |name: &&str| {
        let on = yes_or_no(false);
        let mut row = vec![text(format!("stage/sql/{name}")), text(on), text(on), text("")];
        row.extend([Value::Null, Value::Int(0), Value::Null]);
        row
    };
    Ok(stages::NAMES.iter().map(row).collect())
}
