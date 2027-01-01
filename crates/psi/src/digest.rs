// Copyright (c) 2008, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/perfschema/pfs_digest.cc.

//! The statements summed up by their digest and the database that they ran in.

use crate::now_micros;
use crate::stat::{Aggregate, Histogram, StatementStat};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};

/// `sql_digest_storage`. Its hash is made when somebody reads it.
#[derive(Debug, PartialEq, Eq)]
pub struct Digest {
    pub tokens: Vec<u8>,
    /// The number of the collation of its text
    pub cs: u32,
}

/// A statement that had this digest
#[derive(Clone, Debug, Default)]
pub struct Sample {
    pub text: Vec<u8>,
    /// `m_query_sample_truncated`
    pub is_cut: bool,
    pub cs: u32,
    /// Microseconds since 1970
    pub seen: u64,
    /// How long it took, in nanoseconds
    pub time: u64,
}

/// `PFS_statements_digest_stat`
#[derive(Clone, Debug, Default)]
pub struct DigestStat {
    /// `None`: all that found no place
    pub digest: Option<Arc<Digest>>,
    pub schema: Option<Vec<u8>>,
    pub first_seen: u64,
    pub last_seen: u64,
    pub stat: StatementStat,
    pub histogram: Histogram,
    pub sample: Option<Sample>,
}

/// `PFS_digest_key`: the database and the tokens, whatever the character set
#[derive(Debug)]
struct Key(Option<Arc<[u8]>>, Arc<Digest>);

impl PartialEq for Key {
    fn eq(&self, other: &Key) -> bool {
        self.1.tokens == other.1.tokens && self.0 == other.0
    }
}

impl Eq for Key {}

impl std::hash::Hash for Key {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        (&self.0, &self.1.tokens).hash(state);
    }
}

#[derive(Default)]
struct Digests {
    places: HashMap<Key, usize>,
    /// The first is for those that found no place.
    all: Vec<DigestStat>,
}

static DIGESTS: LazyLock<Mutex<Digests>> = LazyLock::new(Mutex::default);
/// `global_statements_histogram`
pub static GLOBAL_HISTOGRAM: LazyLock<Mutex<Histogram>> = LazyLock::new(Mutex::default);

/// `performance_schema_digests_size`, with one for the statements that find no place
pub static DIGESTS_SIZE: AtomicUsize = AtomicUsize::new(10_000);
/// `performance_schema_max_digest_sample_age`, in seconds
pub static MAX_DIGEST_SAMPLE_AGE: AtomicU64 = AtomicU64::new(60);
pub static DIGEST_LOST: AtomicU64 = AtomicU64::new(0);

/// A statement without a digest, for the histogram of all
pub(crate) fn count_undigested(time: Option<u64>) {
    if let Some(time) = time {
        GLOBAL_HISTOGRAM.lock().increment(time);
    }
}

/// `find_or_create_digest`, and what `end_statement` does with it
pub(crate) fn count_digest(
    schema: Option<&Arc<[u8]>>,
    digest: &Arc<Digest>,
    stat: &StatementStat,
    time: Option<u64>,
    text: Option<(&[u8], u32)>,
) {
    let size = DIGESTS_SIZE.load(Relaxed);
    count_undigested(time);
    if size == 0 {
        return;
    }
    let now = now_micros();
    let mut digests = DIGESTS.lock();
    let Digests { places, all } = &mut *digests;
    if all.is_empty() {
        all.push(DigestStat::default());
    }
    let key = Key(schema.cloned(), digest.clone());
    let place = match places.get(&key) {
        Some(&place) => place,
        None if all.len() < size => {
            all.push(DigestStat {
                digest: Some(digest.clone()),
                schema: schema.map(|schema| schema.to_vec()),
                first_seen: now,
                ..DigestStat::default()
            });
            places.insert(key, all.len() - 1);
            all.len() - 1
        }
        None => {
            DIGEST_LOST.fetch_add(1, Relaxed);
            0
        }
    };
    let found = &mut all[place];
    if found.first_seen == 0 {
        found.first_seen = now;
    }
    found.last_seen = now;
    found.stat.aggregate(stat);
    if let Some(time) = time {
        found.histogram.increment(time);
    }
    let Some((text, cs)) = text.filter(|(text, _)| !text.is_empty()) else {
        return;
    };
    let age = MAX_DIGEST_SAMPLE_AGE.load(Relaxed) * 1_000_000;
    let is_old = |sample: &Sample| age > 0 && now - sample.seen > age;
    let time = time.unwrap_or(0);
    if found
        .sample
        .as_ref()
        .is_none_or(|sample| time > sample.time || is_old(sample))
    {
        let max = crate::MAX_SQL_TEXT.load(Relaxed);
        found.sample = Some(Sample {
            text: text[..text.len().min(max)].to_vec(),
            is_cut: text.len() > max,
            cs,
            seen: now,
            time,
        });
    }
}

/// All digests, in the order in which they came; the one for what found no place only if there is such.
pub fn digests() -> Vec<DigestStat> {
    let digests = DIGESTS.lock();
    let counted = digests.all.iter().filter(|d| d.stat.timer.count > 0);
    counted.cloned().collect()
}

/// `reset_esms_by_digest`
pub fn reset_digests() {
    *DIGESTS.lock() = Digests::default();
}

/// `reset_histogram_by_digest`
pub fn reset_digest_histograms() {
    DIGESTS.lock().all.iter_mut().for_each(|d| d.histogram.reset());
}
