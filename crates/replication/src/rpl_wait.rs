// Copyright (c) 2006, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/rpl_rli.cc (wait_for_pos).

//! `SOURCE_POS_WAIT`: until the applier has come to a place in the log of its source.

use crate::rpl_msr::{Channel, Running};
use binlog_event::BIN_LOG_HEADER_SIZE;
use session::stages::stage_waiting_for_the_replica_thread_to_advance_position;
use session::{KilledState, Thd};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The name without its number, and the number
fn split(name: &str) -> Option<(&str, u64)> {
    let (stem, number) = name.rsplit('/').next()?.rsplit_once('.')?;
    Some((stem, number.parse().ok()?))
}

/// How many events it has waited for; -1 when the time was over, `None` for NULL: the applier does not run, or stops, or has another source now.
pub fn wait_for_pos(thd: &mut Thd, channel: &Arc<Channel>, log: &str, pos: i64, timeout: f64) -> Option<i64> {
    if !channel.rli.lock().inited || pos < 0 {
        return None;
    }
    let (stem, number) = split(log)?;
    let pos = (pos as u64).max(BIN_LOG_HEADER_SIZE);
    let until = (timeout > 0.0).then(|| Instant::now() + Duration::from_secs_f64(timeout.min(1e9)));
    let own = channel.clone();
    thd.shared.enter_cond(move || {
        let _guard = own.rli.lock();
        own.data_cond.notify_all();
    });
    let stage = thd.enter_stage(stage_waiting_for_the_replica_thread_to_advance_position);
    let mut rli = channel.rli.lock();
    let (abort, mut events) = (rli.abort_pos_wait, 0);
    let result = loop {
        // The lock on the state of the thread comes after that on the place, here alone; who holds it never waits for the place.
        if thd.shared.killed() != KilledState::NotKilled
            || rli.abort_pos_wait != abort
            || channel.sql.running() == Running::No
        {
            break None;
        }
        if !rli.master_log_name.is_empty() && !rli.is_master_pos_invalid {
            let Some((own_stem, own_number)) = split(&rli.master_log_name) else {
                break None;
            };
            if own_stem != stem {
                break None;
            }
            if own_number > number || own_number == number && rli.master_log_pos >= pos {
                break Some(events);
            }
        }
        match until {
            Some(until) => {
                if channel.data_cond.wait_until(&mut rli, until).timed_out() {
                    break Some(-1);
                }
            }
            // An applier that ends tells of it; the time only guards against a stop that nobody has told of.
            None => drop(channel.data_cond.wait_for(&mut rli, Duration::from_secs(1))),
        }
        events += 1;
    };
    drop(rli);
    thd.shared.exit_cond();
    thd.enter_stage(stage);
    result
}
