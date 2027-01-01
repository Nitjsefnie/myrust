// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/myisam/sort.cc.

//! The keys of an index in order: in memory as far as the sort buffer goes, then in runs on disk, which are merged. No two keys are equal, since
//! the pointers to their rows are not, so the order does not depend on how they are sorted.

use crate::my_compare::ha_key_cmp;
use crate::myisamdef::*;
use errors::HaError;
use handler::HaResult;
use session::io_cache::{DISK_BUFFER_SIZE, IoCache};
use session::{Reported, Thd};
use std::cmp::Ordering;
use std::collections::BinaryHeap;

/// Keys that came one after the other, and where each begins.
#[derive(Default)]
struct Run {
    bytes: Vec<u8>,
    places: Vec<(usize, usize)>,
}

/// `MI_SORT_PARAM`, as far as it is about sorting.
pub struct KeySort<'a> {
    segs: &'a [HaKeyseg],
    memory: usize,
    run: Run,
    runs: Vec<IoCache>,
}

/// The first key of a run in the heap; the least comes first.
struct Head<'a> {
    segs: &'a [HaKeyseg],
    key: Vec<u8>,
    run: usize,
}

fn compare(segs: &[HaKeyseg], a: &[u8], b: &[u8]) -> Ordering {
    ha_key_cmp(segs, a, b, USE_WHOLE_KEY, SEARCH_SAME).cmp(&0)
}

impl Ord for Head<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        compare(self.segs, &other.key, &self.key)
    }
}
impl PartialOrd for Head<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl PartialEq for Head<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}
impl Eq for Head<'_> {}

impl Run {
    fn sort(&mut self, segs: &[HaKeyseg]) {
        let bytes = &self.bytes;
        self.places
            .sort_unstable_by(|a, b| compare(segs, &bytes[a.0..], &bytes[b.0..]));
    }
}

/// The error of a temporary file has been reported.
fn told(_: Reported) -> HaError {
    HaError(-1)
}

fn read_key(thd: &mut Thd, file: &mut IoCache) -> HaResult<Option<Vec<u8>>> {
    let mut length = [0; 2];
    if !file.read(thd, &mut length).map_err(told)? {
        return Ok(None);
    }
    let mut key = vec![0; u16::from_le_bytes(length).into()];
    file.read(thd, &mut key).map_err(told)?;
    Ok(Some(key))
}

impl<'a> KeySort<'a> {
    pub fn new(segs: &'a [HaKeyseg], memory: u64) -> KeySort<'a> {
        KeySort {
            segs,
            memory: memory as usize,
            run: Run::default(),
            runs: Vec::new(),
        }
    }

    pub fn push(&mut self, thd: &mut Thd, key: &[u8]) -> HaResult<()> {
        if self.run.bytes.len() + (self.run.places.len() + 1) * size_of::<(usize, usize)>() + key.len() > self.memory
            && !self.run.places.is_empty()
        {
            self.write_keys(thd)?;
        }
        self.run.places.push((self.run.bytes.len(), key.len()));
        self.run.bytes.extend_from_slice(key);
        Ok(())
    }

    /// `write_keys`
    fn write_keys(&mut self, thd: &mut Thd) -> HaResult<()> {
        self.run.sort(self.segs);
        let mut file = IoCache::new(DISK_BUFFER_SIZE);
        for &(start, length) in &self.run.places {
            file.write(thd, &(length as u16).to_le_bytes()).map_err(told)?;
            file.write(thd, &self.run.bytes[start..start + length]).map_err(told)?;
        }
        file.flush(thd).and_then(|()| file.read_from(thd, 0)).map_err(told)?;
        self.runs.push(file);
        self.run.bytes.clear();
        self.run.places.clear();
        Ok(())
    }

    /// `write_index`, `merge_index`: gives all keys in order.
    pub fn finish(
        mut self,
        thd: &mut Thd,
        mut key_write: impl FnMut(&mut Thd, &mut [u8]) -> HaResult<()>,
    ) -> HaResult<()> {
        let mut buff: KeyBuff = [0; MI_MAX_KEY_BUFF];
        let mut give = |thd: &mut Thd, key: &[u8]| {
            buff[..key.len()].copy_from_slice(key);
            key_write(thd, &mut buff)
        };
        if self.runs.is_empty() {
            self.run.sort(self.segs);
            for &(start, length) in &self.run.places {
                give(thd, &self.run.bytes[start..start + length])?;
            }
            return Ok(());
        }
        self.write_keys(thd)?;
        let segs = self.segs;
        let mut heads = BinaryHeap::new();
        for (run, file) in self.runs.iter_mut().enumerate() {
            heads.extend(read_key(thd, file)?.map(|key| Head { segs, key, run }));
        }
        while let Some(head) = heads.pop() {
            give(thd, &head.key)?;
            let run = head.run;
            heads.extend(read_key(thd, &mut self.runs[run])?.map(|key| Head { segs, key, run }));
        }
        Ok(())
    }
}
