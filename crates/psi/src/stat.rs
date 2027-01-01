// Copyright (c) 2008, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/perfschema/pfs_stat.h, pfs_histogram.cc.

//! Sums of events: how many, and how long they took in nanoseconds.

use std::collections::BTreeMap;
use std::sync::LazyLock;

/// A sum that another can be added to
pub trait Aggregate: Default {
    fn aggregate(&mut self, other: &Self);
}

/// `PFS_single_stat`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SingleStat {
    pub count: u64,
    pub sum: u64,
    /// The largest number while nothing was timed
    pub min: u64,
    pub max: u64,
}

impl Default for SingleStat {
    fn default() -> SingleStat {
        SingleStat {
            count: 0,
            sum: 0,
            min: u64::MAX,
            max: 0,
        }
    }
}

impl SingleStat {
    /// `aggregate_value`, `aggregate_many_value`, or without a time `aggregate_counted`
    #[inline]
    pub fn add(&mut self, count: u64, time: Option<u64>) {
        self.count += count;
        if let Some(time) = time {
            self.sum += time;
            self.min = self.min.min(time);
            self.max = self.max.max(time);
        }
    }

    pub fn has_timed_stats(&self) -> bool {
        self.min <= self.max
    }
}

impl Aggregate for SingleStat {
    fn aggregate(&mut self, other: &SingleStat) {
        self.count += other.count;
        self.sum += other.sum;
        self.min = self.min.min(other.min);
        self.max = self.max.max(other.max);
    }
}

macro_rules! aggregate {
    ($name:ident { $($field:ident),* }) => {
        impl Aggregate for $name {
            fn aggregate(&mut self, other: &$name) {
                $(self.$field.aggregate(&other.$field);)*
            }
        }
    };
}

impl Aggregate for u64 {
    fn aggregate(&mut self, other: &u64) {
        *self += other;
    }
}

/// `PFS_byte_stat`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ByteStat {
    pub waits: SingleStat,
    pub bytes: u64,
}
aggregate!(ByteStat { waits, bytes });

/// `PFS_file_io_stat`, `PFS_socket_io_stat`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IoStat {
    pub read: ByteStat,
    pub write: ByteStat,
    pub misc: ByteStat,
}
aggregate!(IoStat { read, write, misc });

/// `PFS_table_io_stat`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TableIoStat {
    pub fetch: SingleStat,
    pub insert: SingleStat,
    pub update: SingleStat,
    pub delete: SingleStat,
}
aggregate!(TableIoStat {
    fetch,
    insert,
    update,
    delete
});

impl TableIoStat {
    pub fn is_empty(&self) -> bool {
        [&self.fetch, &self.insert, &self.update, &self.delete]
            .iter()
            .all(|s| s.count == 0)
    }
}

/// What a statement did
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StatementCounters {
    /// In nanoseconds
    pub lock_time: u64,
    pub rows_affected: u64,
    pub rows_sent: u64,
    pub rows_examined: u64,
    pub created_tmp_disk_tables: u64,
    pub created_tmp_tables: u64,
    pub select_full_join: u64,
    pub select_full_range_join: u64,
    pub select_range: u64,
    pub select_range_check: u64,
    pub select_scan: u64,
    pub sort_merge_passes: u64,
    pub sort_range: u64,
    pub sort_rows: u64,
    pub sort_scan: u64,
    pub no_index_used: u64,
    pub no_good_index_used: u64,
}
aggregate!(StatementCounters {
    lock_time,
    rows_affected,
    rows_sent,
    rows_examined,
    created_tmp_disk_tables,
    created_tmp_tables,
    select_full_join,
    select_full_range_join,
    select_range,
    select_range_check,
    select_scan,
    sort_merge_passes,
    sort_range,
    sort_rows,
    sort_scan,
    no_index_used,
    no_good_index_used
});

/// `PFS_statement_stat`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StatementStat {
    pub timer: SingleStat,
    pub error_count: u64,
    pub warning_count: u64,
    pub counters: StatementCounters,
    pub cpu_time: u64,
    pub count_secondary: u64,
}
aggregate!(StatementStat {
    timer,
    error_count,
    warning_count,
    counters,
    cpu_time,
    count_secondary
});

/// `PFS_transaction_stat`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TransactionStat {
    pub read_write: SingleStat,
    pub read_only: SingleStat,
    pub savepoint_count: u64,
    pub rollback_to_savepoint_count: u64,
    pub release_savepoint_count: u64,
}
aggregate!(TransactionStat {
    read_write,
    read_only,
    savepoint_count,
    rollback_to_savepoint_count,
    release_savepoint_count
});

/// `PFS_error_single_stat`; the times are microseconds since 1970.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ErrorStat {
    pub raised: u64,
    pub handled: u64,
    pub first_seen: u64,
    pub last_seen: u64,
}

impl Aggregate for ErrorStat {
    fn aggregate(&mut self, other: &ErrorStat) {
        if other.raised + other.handled == 0 {
            return;
        }
        if self.first_seen == 0 || other.first_seen < self.first_seen {
            self.first_seen = other.first_seen;
        }
        self.last_seen = self.last_seen.max(other.last_seen);
        self.raised += other.raised;
        self.handled += other.handled;
    }
}

/// A sum for each instrument that was used, by its index. A thread comes by few of them, and mostly by the same.
#[derive(Clone, Debug)]
pub struct PerClass<T>(Vec<(u32, T)>);

impl<T> Default for PerClass<T> {
    fn default() -> PerClass<T> {
        PerClass(Vec::new())
    }
}

impl<T: Aggregate> PerClass<T> {
    #[inline]
    pub fn of(&mut self, index: u32) -> &mut T {
        let place = self.0.iter().position(|(i, _)| *i == index).unwrap_or_else(|| {
            self.0.push((index, T::default()));
            self.0.len() - 1
        });
        &mut self.0[place].1
    }
    pub fn get(&self, index: u32) -> Option<&T> {
        self.0.iter().find(|(i, _)| *i == index).map(|(_, sum)| sum)
    }
}

impl<T: Aggregate> Aggregate for PerClass<T> {
    fn aggregate(&mut self, other: &PerClass<T>) {
        other.0.iter().for_each(|(index, sum)| self.of(*index).aggregate(sum));
    }
}

/// Everything that is summed up for a thread, an account, a user, a host, or the server
#[derive(Clone, Debug, Default)]
pub struct Stats {
    pub waits: PerClass<SingleStat>,
    pub stages: PerClass<SingleStat>,
    pub statements: PerClass<StatementStat>,
    pub transactions: TransactionStat,
    /// By the number of the error
    pub errors: BTreeMap<u32, ErrorStat>,
}

impl Aggregate for Stats {
    fn aggregate(&mut self, other: &Stats) {
        self.waits.aggregate(&other.waits);
        self.stages.aggregate(&other.stages);
        self.statements.aggregate(&other.statements);
        self.transactions.aggregate(&other.transactions);
        for (code, sum) in &other.errors {
            self.errors.entry(*code).or_default().aggregate(sum);
        }
    }
}

/// `NUMBER_OF_BUCKETS`
pub const NUMBER_OF_BUCKETS: usize = 450;

/// Where the buckets of a histogram begin, in picoseconds: each is 4.7 percent higher than the one before, from 10 microseconds on.
pub static BUCKET_TIMERS: LazyLock<Vec<u64>> = LazyLock::new(|| {
    // `BUCKET_BASE_FACTOR`: the 50th root of 10
    const FACTOR: f64 = 1.0471285480508996;
    let mut timer = 10_000_000.0;
    let mut timers = vec![0];
    for _ in 1..NUMBER_OF_BUCKETS {
        timers.push(timer as u64);
        timer *= FACTOR;
    }
    timers.push(u64::MAX);
    timers
});

/// `PFS_histogram`
#[derive(Clone, Debug, Default)]
pub struct Histogram(Vec<u64>);

impl Histogram {
    pub fn increment(&mut self, nanoseconds: u64) {
        if self.0.is_empty() {
            self.0.resize(NUMBER_OF_BUCKETS, 0);
        }
        let picoseconds = nanoseconds.saturating_mul(1000);
        let bucket = BUCKET_TIMERS.partition_point(|&start| start <= picoseconds) - 1;
        self.0[bucket.min(NUMBER_OF_BUCKETS - 1)] += 1;
    }
    /// Empty: nothing was counted.
    pub fn buckets(&self) -> &[u64] {
        &self.0
    }
    pub fn reset(&mut self) {
        self.0.clear();
    }
}
