// Copyright (c) 2016, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/temptable/.

//! The engine TempTable: temporary tables of the server in memory, with rows of any length, a hash or B-tree index, and limits: for one table
//! (`tmp_table_size`) and for all together (`temptable_max_ram`, `temptable_max_mmap`). A table that would go over one is full, and the
//! server moves it to disk.

mod allocator;
mod handler;
mod index;
mod row;
mod table;

pub use handler::{HaTemptable, TemptableHton};
