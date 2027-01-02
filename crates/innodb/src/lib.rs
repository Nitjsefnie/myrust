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
//! 5. `srv0start::srv_start` opens a data directory, applies its redo log if it was not closed cleanly, and starts the
//!    buffer pool, the page cleaner and the checkpointer; `srv_t::shutdown` closes the directory. Nothing is rolled back.
//! 6. Pages are read and changed through a [`mtr0mtr::mtr_t`], which logs the changes. Before one that changes pages,
//!    and without any latch, comes `log_sys().free_check()`.
//!
//! B-tree changes, the allocation of pages and transactions come on top.

#![allow(non_camel_case_types, non_snake_case, non_upper_case_globals)]

pub mod btr0btr;
pub mod btr0cur;
pub mod btr0pcur;
pub mod buf0buf;
pub mod buf0checksum;
pub mod buf0dblwr;
pub mod buf0flu;
pub mod buf0lru;
pub mod data0data;
pub mod data0type;
pub mod db0err;
pub mod ddl0ddl;
pub mod ddl0fts;
pub mod dict0boot;
pub mod dict0crea;
pub mod dict0dict;
pub mod dict0mem;
pub mod dict0persist;
pub mod dict0sdi;
pub mod dict0stats;
pub mod fil0fil;
pub mod fil0types;
pub mod fsp0fsp;
pub mod fsp0types;
pub mod fts0ast;
pub mod fts0fts;
pub mod fts0opt;
pub mod fts0plugin;
pub mod fts0que;
pub mod fts0sql;
pub mod fts0types;
pub mod fut0lst;
pub mod gis0geo;
pub mod gis0rtree;
pub mod gis0sea;
pub mod ibuf0ibuf;
pub mod lob0impl;
pub mod lob0ins;
pub mod lob0lob;
pub mod lob0purge;
pub mod lock0lock;
pub mod lock0prdt;
pub mod log0ddl;
pub mod log0files_io;
pub mod log0log;
pub mod log0recv;
pub mod mach0data;
pub mod mtr0log;
pub mod mtr0mtr;
pub mod mtr0types;
pub mod os0file;
pub mod page0cur;
pub mod page0page;
pub mod read0read;
pub mod rem0cmp;
pub mod rem0rec;
pub mod row0ins;
pub mod row0mysql;
pub mod row0purge;
pub mod row0row;
pub mod row0sel;
pub mod row0sys;
pub mod row0uins;
pub mod row0umod;
pub mod row0undo;
pub mod row0upd;
pub mod row0vers;
pub mod srv0srv;
pub mod srv0start;
pub mod sync0debug;
pub mod sync0rw;
pub mod sync0sync;
pub mod sync0types;
pub mod trx0purge;
pub mod trx0rec;
pub mod trx0roll;
pub mod trx0rseg;
pub mod trx0sys;
pub mod trx0trx;
pub mod trx0undo;
pub mod undo;
pub mod univ;
pub mod ut0crc32;
pub mod ut0mem;
