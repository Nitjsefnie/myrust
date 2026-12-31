// Copyright (c) 1994, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/. Every module names its files.

//! InnoDB: its files bit for bit, from the pages up.
//!
//! # How a caller uses it
//!
//! 1. `univ::srv_page_size_set(size)` and `rem0cmp::charsets_init(…)`, once, before anything else.
//! 2. A table is a [`dict0mem::dict_table_t`], built by [`dict0dict::dict_table_build`] from a definition and index
//!    specifications. It never changes and is shared by `Arc`.
//! 3. A page is a byte slice of the page size, a record a page and the offset of its origin.
//!    [`rem0rec::rec_get_offsets`] finds the fields of a record, [`rem0rec::rec_get_nth_field`] reads one.
//! 4. Rows and keys come and go as [`data0data::dtuple_t`], the values in InnoDB's stored form;
//!    [`row0sel::row_sel_field_store_in_mysql_format`] and [`row0mysql::row_mysql_store_col_in_innobase_format`]
//!    convert single values from and to the form of MySQL's record buffer.
//!
//! 5. Pages in memory: `fil0fil::fil_init`, `buf0dblwr::Pages` to mend torn pages after a crash, `buf0buf::buf_pool_init`,
//!    then `buf0flu::buf_flush_page_cleaner::start`. From then on any thread gets a page with
//!    [`buf0buf::buf_pool_t::page_get`], as a guard that holds its latch. To stop: stop the cleaner, `flush_sync`,
//!    `buf_pool_free`, `fil_close_all_files`.
//!
//! The redo log, B-tree changes and transactions come on top.

#![allow(non_camel_case_types, non_snake_case, non_upper_case_globals)]

pub mod buf0buf;
pub mod buf0checksum;
pub mod buf0dblwr;
pub mod buf0flu;
pub mod buf0lru;
pub mod data0data;
pub mod data0type;
pub mod db0err;
pub mod dict0dict;
pub mod dict0mem;
pub mod dict0sdi;
pub mod fil0fil;
pub mod fil0types;
pub mod fsp0fsp;
pub mod fsp0types;
pub mod fut0lst;
pub mod lob0lob;
pub mod mach0data;
pub mod os0file;
pub mod page0page;
pub mod rem0cmp;
pub mod rem0rec;
pub mod row0mysql;
pub mod row0row;
pub mod row0sel;
pub mod sync0debug;
pub mod sync0rw;
pub mod sync0sync;
pub mod sync0types;
pub mod trx0sys;
pub mod trx0undo;
pub mod univ;
pub mod ut0crc32;
pub mod ut0mem;
