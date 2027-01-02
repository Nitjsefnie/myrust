// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/mysqld.cc (process_opt_pfs_instrument), storage/perfschema/pfs_server.cc.

//! What the options say of the performance schema, given to `psi` before anything is measured.

use crate::options::collected;
use error_log::{WARNING_LEVEL, log_err};
use errors::ER_INVALID_INSTRUMENT;
use psi::{ClassConfig, ClassType, Consumer};
use session::GLOBAL;
use session::Value;
use session::status_vars::register_status;
use std::sync::atomic::Ordering::Relaxed;

/// `NAME=VALUE`, one pair of quotes and spaces around either allowed: the pattern, whether it is enabled and timed
fn parse_instrument(text: &str) -> Option<(String, bool, bool)> {
    let space = |c: char| c.is_ascii_whitespace();
    let quotes = |s: &str| s.matches('\'').count();
    let (name, value) = text.split_once('=')?;
    let bare = name.trim_start_matches(|c| space(c) || c == '\'');
    let opened = quotes(&name[..name.len() - bare.len()]);
    let name = bare.trim_end_matches(space);
    let name = name.strip_suffix('/').unwrap_or(name);
    let value = value.trim_start_matches(space);
    let bare = value.trim_end_matches(|c| space(c) || c == '\'');
    let closed = quotes(&value[bare.len()..]);
    if opened > 1 || closed > opened || name.is_empty() {
        return None;
    }
    let (enabled, timed) = psi::instrument_value(bare)?;
    Some((name.into(), enabled, timed))
}

pub fn configure() {
    let mut config = ClassConfig {
        is_off: !GLOBAL.performance_schema.get(),
        ..ClassConfig::default()
    };
    for text in collected("performance_schema_instrument") {
        let text = String::from_utf8_lossy(&text);
        match parse_instrument(&text) {
            Some(instrument) => config.instruments.push(instrument),
            None => log_err!(WARNING_LEVEL, ER_INVALID_INSTRUMENT, &*text),
        }
    }
    macro_rules! sizes {
        ($($place:expr => $variable:ident),* $(,)?) => {
            $($place = Some(GLOBAL.$variable.get() as usize);)*
        };
    }
    let max = &mut config.max;
    sizes! {
        max[ClassType::Mutex as usize] => performance_schema_max_mutex_classes,
        max[ClassType::Rwlock as usize] => performance_schema_max_rwlock_classes,
        max[ClassType::Cond as usize] => performance_schema_max_cond_classes,
        max[ClassType::File as usize] => performance_schema_max_file_classes,
        max[ClassType::Socket as usize] => performance_schema_max_socket_classes,
        max[ClassType::Stage as usize] => performance_schema_max_stage_classes,
        max[ClassType::Statement as usize] => performance_schema_max_statement_classes,
        max[ClassType::Memory as usize] => performance_schema_max_memory_classes,
        config.max_thread => performance_schema_max_thread_classes,
        config.max_logger => performance_schema_max_logger_classes,
        config.max_meter => performance_schema_max_meter_classes,
        config.max_metric => performance_schema_max_metric_classes,
    }
    psi::configure(config);
    let sizes = [
        (
            &psi::SETUP_ACTORS_SIZE,
            GLOBAL.performance_schema_setup_actors_size.get(),
        ),
        (
            &psi::SETUP_OBJECTS_SIZE,
            GLOBAL.performance_schema_setup_objects_size.get(),
        ),
        (&psi::MAX_THREADS, GLOBAL.performance_schema_max_thread_instances.get()),
        (&psi::ERROR_SIZE, GLOBAL.performance_schema_error_size.get()),
    ];
    for (size, value) in sizes {
        // -1: as many as there are
        size.store(usize::try_from(value).unwrap_or(usize::MAX), Relaxed);
    }
    // -1: what it is made with
    macro_rules! made_with {
        ($($place:expr => $variable:ident),* $(,)?) => {
            $(if let Ok(size) = usize::try_from(GLOBAL.$variable.get()) {
                $place.store(size, Relaxed);
            })*
        };
    }
    made_with! {
        psi::DIGESTS_SIZE => performance_schema_digests_size,
        psi::WAITS_HISTORY[0] => performance_schema_events_waits_history_size,
        psi::WAITS_HISTORY[1] => performance_schema_events_waits_history_long_size,
        psi::STAGES_HISTORY[0] => performance_schema_events_stages_history_size,
        psi::STAGES_HISTORY[1] => performance_schema_events_stages_history_long_size,
        psi::STATEMENTS_HISTORY[0] => performance_schema_events_statements_history_size,
        psi::STATEMENTS_HISTORY[1] => performance_schema_events_statements_history_long_size,
        psi::TRANSACTIONS_HISTORY[0] => performance_schema_events_transactions_history_size,
        psi::TRANSACTIONS_HISTORY[1] => performance_schema_events_transactions_history_long_size,
        psi::STATEMENT_STACK => performance_schema_max_statement_stack,
        psi::MAX_SQL_TEXT => performance_schema_max_sql_text_length,
    }
    macro_rules! consumers {
        ($($consumer:ident => $variable:ident),* $(,)?) => {
            $(Consumer::$consumer.set(GLOBAL.$variable.get());)*
        };
    }
    consumers! {
        EventsStagesCurrent => performance_schema_consumer_events_stages_current,
        EventsStagesHistory => performance_schema_consumer_events_stages_history,
        EventsStagesHistoryLong => performance_schema_consumer_events_stages_history_long,
        EventsStatementsCpu => performance_schema_consumer_events_statements_cpu,
        EventsStatementsCurrent => performance_schema_consumer_events_statements_current,
        EventsStatementsHistory => performance_schema_consumer_events_statements_history,
        EventsStatementsHistoryLong => performance_schema_consumer_events_statements_history_long,
        EventsTransactionsCurrent => performance_schema_consumer_events_transactions_current,
        EventsTransactionsHistory => performance_schema_consumer_events_transactions_history,
        EventsTransactionsHistoryLong => performance_schema_consumer_events_transactions_history_long,
        EventsWaitsCurrent => performance_schema_consumer_events_waits_current,
        EventsWaitsHistory => performance_schema_consumer_events_waits_history,
        EventsWaitsHistoryLong => performance_schema_consumer_events_waits_history_long,
        GlobalInstrumentation => performance_schema_consumer_global_instrumentation,
        ThreadInstrumentation => performance_schema_consumer_thread_instrumentation,
        StatementsDigest => performance_schema_consumer_statements_digest,
    }
    macro_rules! lost {
        ($($name:literal => $class_type:ident),* $(,)?) => {
            $(register_status($name, |_| {
                Value::Uint(psi::classes().lost[ClassType::$class_type as usize] as u64)
            });)*
        };
    }
    lost! {
        "Performance_schema_mutex_classes_lost" => Mutex,
        "Performance_schema_rwlock_classes_lost" => Rwlock,
        "Performance_schema_cond_classes_lost" => Cond,
        "Performance_schema_file_classes_lost" => File,
        "Performance_schema_socket_classes_lost" => Socket,
        "Performance_schema_stage_classes_lost" => Stage,
        "Performance_schema_statement_classes_lost" => Statement,
        "Performance_schema_memory_classes_lost" => Memory,
    }
    register_status("Performance_schema_thread_classes_lost", |_| {
        Value::Uint(psi::classes().threads_lost as u64)
    });
    register_status("Performance_schema_logger_lost", |_| {
        Value::Uint(psi::classes().loggers_lost as u64)
    });
    register_status("Performance_schema_meter_lost", |_| {
        Value::Uint(psi::classes().meters_lost as u64)
    });
    register_status("Performance_schema_metric_lost", |_| {
        Value::Uint(psi::classes().metrics_lost as u64)
    });
    register_status("Performance_schema_thread_instances_lost", |_| {
        Value::Uint(psi::THREAD_LOST.load(Relaxed))
    });
    psi::set_thread(psi::new_thread("thread/sql/main", None));
}

#[cfg(test)]
mod tests {
    use super::parse_instrument;

    #[test]
    fn quotes_come_in_pairs() {
        let of = |text| parse_instrument(text);
        assert_eq!(of(" foo/%/bar/  =  ON  "), Some(("foo/%/bar".into(), true, true)));
        assert_eq!(of("'%=counted'"), Some(("%".into(), true, false)));
        for wrong in ["'' foo/%/bar = ON ''", "%='OFF''", "foo", "foo=", "=on", "foo=maybe"] {
            assert_eq!(of(wrong), None, "{wrong}");
        }
    }
}
