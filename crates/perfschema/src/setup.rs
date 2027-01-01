// Copyright (c) 2008, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/perfschema/table_setup_{actors,consumers,instruments,loggers,meters,metrics,objects,threads}.cc.

//! The `setup_…` tables. What they hold lies in `psi`, where it is asked for.

use crate::{Row, StateTable, Texts, Value, register, text, yes_or_no};
use errors::HaError;
use handler::HaResult;
use psi::{CONSUMERS, LOG_LEVELS, OBJECT_TYPES, SetupActor, SetupError, SetupObject, classes};
use session::{GLOBAL, Reported, Thd};
use std::sync::atomic::Ordering::Relaxed;

type Rows = Result<Vec<Row>, Reported>;

pub fn init() {
    let setup = [
        (
            "setup_consumers",
            setup_consumers as fn(&mut Thd) -> Rows,
            change_consumer as crate::Change,
        ),
        ("setup_instruments", setup_instruments, change_instrument),
        ("setup_threads", setup_threads, change_thread_class),
        ("setup_loggers", setup_loggers, change_logger),
        ("setup_meters", setup_meters, change_meter),
    ];
    for (name, rows, change) in setup {
        let table = StateTable::readonly(rows);
        register(
            name,
            StateTable {
                change: Some(change),
                ..table
            },
        );
    }
    register("setup_metrics", StateTable::readonly(setup_metrics));
    register(
        "setup_actors",
        StateTable {
            rows: setup_actors,
            truncate: Some(|_| {
                psi::ACTORS.truncate();
                Ok(())
            }),
            change: Some(change_actor),
        },
    );
    register(
        "setup_objects",
        StateTable {
            rows: setup_objects,
            truncate: Some(|_| {
                psi::OBJECTS.truncate();
                Ok(())
            }),
            change: Some(change_object),
        },
    );
}

/// The value of an ENUM of YES and NO; anything else is refused.
pub(crate) fn is_yes(value: &Option<Vec<u8>>) -> HaResult<bool> {
    match value.as_deref() {
        Some(b"YES") => Ok(true),
        Some(b"NO") => Ok(false),
        _ => Err(HaError::NO_REFERENCED_ROW),
    }
}

/// Of a row that UPDATE changes: all but these columns stay as they are.
pub(crate) fn only<'a>(old: Option<&Texts>, new: Option<&'a Texts>, columns: &[usize]) -> HaResult<&'a Texts> {
    let (Some(old), Some(new)) = (old, new) else {
        return Err(HaError::WRONG_COMMAND);
    };
    let mut stays = (0..old.len()).filter(|i| !columns.contains(i));
    if stays.all(|i| old[i] == new[i]) {
        Ok(new)
    } else {
        Err(HaError::WRONG_COMMAND)
    }
}

pub(crate) fn name_of(row: &Texts) -> String {
    String::from_utf8_lossy(row[0].as_deref().unwrap_or_default()).into_owned()
}

fn or_null(text: Option<&str>) -> Value {
    text.map_or(Value::Null, crate::text)
}

fn setup_consumers(_: &mut Thd) -> Rows {
    let row = |(consumer, name): &(psi::Consumer, &str)| vec![text(name), yes_or_no(consumer.is_on())];
    Ok(CONSUMERS.iter().map(row).collect())
}

fn change_consumer(_: &mut Thd, old: Option<&Texts>, new: Option<&Texts>) -> HaResult<()> {
    let new = only(old, new, &[1])?;
    let name = name_of(new);
    let consumer = CONSUMERS.iter().find(|(_, n)| *n == name);
    consumer.ok_or(HaError::RECORD_DELETED)?.0.set(is_yes(&new[1])?);
    Ok(())
}

fn setup_instruments(_: &mut Thd) -> Rows {
    let row = |class: &psi::InstrClass| {
        let timed = if class.can_be_timed {
            yes_or_no(class.is_timed())
        } else {
            Value::Null
        };
        let flags = match class.has_flags {
            true => text(if class.is_controlled() { "controlled" } else { "" }),
            false => Value::Null,
        };
        let mut row = vec![
            text(class.name),
            yes_or_no(class.is_enabled()),
            timed,
            text(class.properties),
            flags,
        ];
        row.extend([Value::Uint(class.volatility.into()), or_null(class.documentation)]);
        row
    };
    Ok(classes().instruments.iter().map(row).collect())
}

fn change_instrument(_: &mut Thd, old: Option<&Texts>, new: Option<&Texts>) -> HaResult<()> {
    let new = only(old, new, &[1, 2, 4])?;
    let class = classes().find(&name_of(new)).ok_or(HaError::RECORD_DELETED)?;
    class.set_enabled(new[1].as_deref() == Some(b"YES"));
    class.set_timed(new[2].as_deref() == Some(b"YES"));
    class.set_controlled(new[4].as_deref() == Some(b"controlled"));
    Ok(())
}

fn setup_threads(_: &mut Thd) -> Rows {
    let row = |class: &psi::ThreadClass| {
        vec![
            text(class.name),
            yes_or_no(class.is_enabled()),
            yes_or_no(class.has_history()),
            text(class.properties),
            Value::Uint(class.volatility.into()),
            or_null(class.documentation),
        ]
    };
    Ok(classes().threads.iter().map(row).collect())
}

fn change_thread_class(_: &mut Thd, old: Option<&Texts>, new: Option<&Texts>) -> HaResult<()> {
    let new = only(old, new, &[1, 2])?;
    let class = classes().find_thread(&name_of(new)).ok_or(HaError::RECORD_DELETED)?;
    class.set_enabled(new[1].as_deref() == Some(b"YES"));
    class.set_history(new[2].as_deref() == Some(b"YES"));
    Ok(())
}

fn setup_loggers(_: &mut Thd) -> Rows {
    let row = |class: &psi::LoggerClass| {
        let level = LOG_LEVELS[class.level.load(Relaxed) as usize];
        vec![text(class.name), text(level), text(class.description)]
    };
    Ok(classes().loggers.iter().map(row).collect())
}

fn change_logger(_: &mut Thd, old: Option<&Texts>, new: Option<&Texts>) -> HaResult<()> {
    let new = only(old, new, &[1])?;
    let name = name_of(new);
    let class = classes().loggers.iter().find(|class| class.name == name);
    let level = LOG_LEVELS.iter().position(|l| new[1].as_deref() == Some(l.as_bytes()));
    let level = level.ok_or(HaError::NO_REFERENCED_ROW)?;
    class.ok_or(HaError::RECORD_DELETED)?.level.store(level as u32, Relaxed);
    Ok(())
}

fn setup_meters(_: &mut Thd) -> Rows {
    let row = |class: &psi::MeterClass| {
        let frequency = Value::Uint(class.frequency.load(Relaxed).into());
        vec![
            text(class.name),
            frequency,
            yes_or_no(class.enabled.load(Relaxed)),
            text(class.description),
        ]
    };
    Ok(classes().meters.iter().map(row).collect())
}

fn change_meter(_: &mut Thd, old: Option<&Texts>, new: Option<&Texts>) -> HaResult<()> {
    let new = only(old, new, &[1, 2])?;
    let name = name_of(new);
    let class = classes().meters.iter().find(|class| class.name == name);
    let class = class.ok_or(HaError::RECORD_DELETED)?;
    let frequency = String::from_utf8_lossy(new[1].as_deref().unwrap_or_default());
    class.frequency.store(frequency.parse().unwrap_or(0), Relaxed);
    class.enabled.store(new[2].as_deref() == Some(b"YES"), Relaxed);
    Ok(())
}

fn setup_metrics(_: &mut Thd) -> Rows {
    let row = |class: &psi::MetricClass| {
        let texts = [
            class.name,
            class.meter,
            class.metric_type,
            class.num_type,
            class.unit,
            class.description,
        ];
        texts.iter().map(text).collect()
    };
    Ok(classes().metrics.iter().map(row).collect())
}

fn of_setup(result: Result<(), SetupError>) -> HaResult<()> {
    result.map_err(|e| match e {
        SetupError::Duplicate => HaError::FOUND_DUPP_KEY,
        SetupError::Full if !GLOBAL.performance_schema.get() => HaError::WRONG_COMMAND,
        SetupError::Full => HaError::RECORD_FILE_FULL,
        SetupError::Deleted => HaError::RECORD_DELETED,
    })
}

fn setup_actors(_: &mut Thd) -> Rows {
    let row = |row: SetupActor| {
        vec![
            text(row.host),
            text(row.user),
            text(row.role),
            yes_or_no(row.enabled),
            yes_or_no(row.history),
        ]
    };
    Ok(psi::ACTORS.rows().into_iter().map(row).collect())
}

fn change_actor(_: &mut Thd, old: Option<&Texts>, new: Option<&Texts>) -> HaResult<()> {
    let actor = |row: &Texts| {
        let part = |i: usize| row[i].clone().unwrap_or_default();
        Ok::<_, HaError>(SetupActor {
            host: part(0),
            user: part(1),
            role: part(2),
            enabled: is_yes(&row[3])?,
            history: is_yes(&row[4])?,
        })
    };
    match (old, new) {
        (Some(_), Some(_)) => of_setup(psi::ACTORS.update(actor(only(old, new, &[3, 4])?)?)),
        (Some(old), None) => of_setup(psi::ACTORS.delete(&actor(old)?)),
        (_, Some(new)) => {
            let new = actor(new)?;
            if new.host.is_empty() || new.user.is_empty() || new.role.is_empty() {
                return Err(HaError::WRONG_COMMAND);
            }
            of_setup(psi::ACTORS.insert(new))
        }
        (None, None) => Ok(()),
    }
}

fn setup_objects(_: &mut Thd) -> Rows {
    let row = |row: SetupObject| {
        vec![
            text(row.object_type),
            text(row.schema),
            text(row.name),
            yes_or_no(row.enabled),
            yes_or_no(row.timed),
        ]
    };
    Ok(psi::OBJECTS.rows().into_iter().map(row).collect())
}

fn change_object(_: &mut Thd, old: Option<&Texts>, new: Option<&Texts>) -> HaResult<()> {
    let object = |row: &Texts| {
        let kind = row[0].as_deref().unwrap_or_default();
        let kind = OBJECT_TYPES.iter().find(|t| t.as_bytes() == kind);
        Ok::<_, HaError>(SetupObject {
            object_type: kind.ok_or(HaError::NO_REFERENCED_ROW)?,
            schema: row[1].clone().unwrap_or_default(),
            name: row[2].clone().unwrap_or_default(),
            enabled: is_yes(&row[3])?,
            timed: is_yes(&row[4])?,
        })
    };
    of_setup(match (old, new) {
        (Some(_), Some(_)) => psi::OBJECTS.update(object(only(old, new, &[3, 4])?)?),
        (Some(old), None) => psi::OBJECTS.delete(&object(old)?),
        (_, Some(new)) => psi::OBJECTS.insert(object(new)?),
        (None, None) => Ok(()),
    })
}
