// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/filesort.cc, sql/uniques.cc and what they include.

//! Sorting rows, and collecting positions without duplicates: in memory, and with files when that is not enough. Nothing here knows an
//! expression: who has them gives their values (`SortSource`).

mod filesort;
mod filesort_utils;
mod priority_queue;
mod sort_param;
mod sorted_rows;
pub mod stl;
mod uniques;

pub use filesort::*;
pub use filesort_utils::{FilesortBuffer, SortAlgorithm};
pub use priority_queue::PriorityQueue;
pub use sort_param::*;
pub use sorted_rows::SortedRows;
pub use uniques::*;
