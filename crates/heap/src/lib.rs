// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/heap/.

//! The engine MEMORY: rows of one length in blocks, hash and B-tree indexes, all gone when the server stops. It is also an engine of temporary
//! tables that the server makes for itself.
//!
//! A pointer of MySQL into a block is a number here: of a record (`rec`), of an entry of a hash index, of a node of a tree. So the order in
//! which rows and equal keys come is MySQL's, but for equal keys of a B-tree: there MySQL goes by the bytes of the record's address.

mod ha_heap;
mod hp_block;
mod hp_hash;
mod hp_table;
mod tree;

pub use ha_heap::{HaHeap, HeapHton};
