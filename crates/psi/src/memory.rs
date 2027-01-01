// Copyright (c) 2010, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/perfschema/pfs_stat.h (PFS_memory_safe_stat, PFS_memory_monitoring_stat).

//! How much memory an instrument has. Only what says of itself that it takes memory is counted; the server's allocator knows no instruments.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// Allocations and their bytes: all, those given back, and the lowest and highest use
#[derive(Debug, Default)]
pub struct MemoryStat {
    count: Usage,
    bytes: Usage,
}

#[derive(Debug, Default)]
struct Usage {
    alloc: AtomicU64,
    free: AtomicU64,
    low: AtomicU64,
    high: AtomicU64,
}

/// `PFS_memory_monitoring_stat`, of the allocations or of the bytes
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemoryUsage {
    pub alloc: u64,
    pub free: u64,
    pub low: u64,
    pub current: u64,
    pub high: u64,
}

impl Usage {
    fn current(&self) -> u64 {
        let free = self.free.load(Relaxed);
        self.alloc.load(Relaxed).saturating_sub(free)
    }

    fn add(&self, n: u64) {
        self.alloc.fetch_add(n, Relaxed);
        self.high.fetch_max(self.current(), Relaxed);
    }

    fn take(&self, n: u64) {
        self.free.fetch_add(n, Relaxed);
        self.low.fetch_min(self.current(), Relaxed);
    }

    /// `rebase`: what is there counts as allocated just now.
    fn rebase(&self) {
        let current = self.current();
        let free = self.free.swap(0, Relaxed);
        self.alloc.fetch_sub(free, Relaxed);
        self.low.store(current, Relaxed);
        self.high.store(current, Relaxed);
    }

    fn get(&self) -> MemoryUsage {
        MemoryUsage {
            alloc: self.alloc.load(Relaxed),
            free: self.free.load(Relaxed),
            low: self.low.load(Relaxed),
            current: self.current(),
            high: self.high.load(Relaxed),
        }
    }
}

impl MemoryStat {
    pub fn count_alloc(&self, count: u64, bytes: u64) {
        self.count.add(count);
        self.bytes.add(bytes);
    }

    pub fn count_free(&self, count: u64, bytes: u64) {
        self.count.take(count);
        self.bytes.take(bytes);
    }

    pub fn rebase(&self) {
        self.count.rebase();
        self.bytes.rebase();
    }

    /// Of the allocations and of the bytes
    pub fn usage(&self) -> [MemoryUsage; 2] {
        [self.count.get(), self.bytes.get()]
    }
}

#[test]
fn what_is_there_outlives_a_truncation() {
    let stat = MemoryStat::default();
    stat.count_alloc(3, 300);
    stat.count_free(1, 100);
    let usage = |alloc, free, low, current, high| MemoryUsage {
        alloc,
        free,
        low,
        current,
        high,
    };
    assert_eq!(stat.usage(), [usage(3, 1, 0, 2, 3), usage(300, 100, 0, 200, 300)]);
    stat.rebase();
    stat.count_free(1, 50);
    assert_eq!(stat.usage(), [usage(2, 1, 1, 1, 2), usage(200, 50, 150, 150, 200)]);
}
